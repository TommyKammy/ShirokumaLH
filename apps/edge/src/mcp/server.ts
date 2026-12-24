// MCPサーバー（段階0の計画08、1A-09）。公式MCP TypeScript SDK v2（`@modelcontextprotocol/server`）で、
// MCP 2026-07-28 の要求だけを受ける（`legacy: "reject"`）。入口は `@better-auth/mcp` の `requireMcpAuth` で守る
// （署名・発行者・audience・期限・DPoPの証明と使い回しを確かめる）。
//
// FastMCPの `EdgeFastMCP` は組み込みの認証がなく（Honoのミドルウェアで入口を守るだけで、本人の情報がツールに
// 届かない）、公式SDK v2の `createMcpHandler` は要求ごとにサーバーを作り、検証済みの `authInfo` をツールに渡せる。
// そこで公式SDK v2を使う（ADR-0001 §5の更新。docs/measurements/08-auth-mcp-local.md）。
//
// ツール:
// - `whoami`: 本人確認（利用者・主ロール・ウェアハウス・トークンのスコープ）。
// - `run_sql`: SQL文を1つ実行する。トークンのスコープが許す能力を超える文は拒否する（仕様書 §9）。
// - describe_object、list_objects、explain、query_history も同じ SQL 実行経路を通す。
//
// セッション: MCPのクライアント（`client_id`）と利用者（`sub`）の組ごとに、Account DOのセッションを1つ開いて使い続ける
// （`USE ROLE` などは次の呼び出しにも残る）。
import { requireMcpAuth } from "@better-auth/mcp";
import { type AuthInfo, McpServer, createMcpHandler } from "@modelcontextprotocol/server";
import { z } from "zod";
import { type Auth, OidcIdentityError, externalIdOf } from "../auth/auth";
import { auditEvent, auditFailure, auditSession, audited } from "../audit";
import { isOperationId } from "../account/service";
import { capabilitiesOf, scopeList } from "../auth/scopes";
import type { Capability } from "../core/types";
import { CoreFailure } from "../core/wasm";
import { type StatementDeps, fromAccount, runStatement } from "../statement";
import { MCP_DEADLINE_MS, checkDeadline, withDeadline } from "./deadline";
import { decodeResult, encodeMcpText, MCP_MAX_BYTES, MCP_MAX_COLUMNS, MCP_MAX_ROWS } from "./result";
import { describeInput, describeSql, explainInput, explainSql, historyInput, historySql, listInput, listSql } from "./tools";

export interface McpDeps extends StatementDeps {
  auth: Auth;
  /** MCPの保護リソースの識別子（auth.ts の mcpResource）。 */
  resource: string;
}

interface Caller {
  subject: string;
  clientId: string;
  scopes: string[];
  allowed: Capability[];
  name: string | null;
}

async function mcpSessionKey(subject: string, clientId: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(`mcp\u0000${subject}\u0000${clientId}`));
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function callerOf(authInfo: AuthInfo | undefined): Caller {
  const extra = (authInfo?.extra ?? {}) as { subject?: unknown; name?: unknown };
  if (authInfo === undefined || typeof extra.subject !== "string") throw new Error("the request is not authenticated");
  return {
    subject: extra.subject,
    clientId: authInfo.clientId,
    scopes: authInfo.scopes,
    allowed: capabilitiesOf(authInfo.scopes),
    name: typeof extra.name === "string" ? extra.name : null,
  };
}

function text(value: unknown, isError = false) {
  return {
    content: [{ type: "text" as const, text: encodeMcpText(value) }],
    ...(isError ? { isError: true } : {}),
  };
}

function failure(e: unknown, operationId?: string) {
  if (e instanceof CoreFailure) {
    const timeoutOperation = e.code === "STATEMENT_TIMEOUT" && operationId !== undefined && isOperationId(operationId)
      ? operationId : undefined;
    return text({
      code: e.code,
      sqlstate: e.sqlstate,
      message: e.message,
      ...(timeoutOperation === undefined ? {} : { operation_id: timeoutOperation }),
    }, true);
  }
  return text({ code: "INTERNAL_ERROR", message: e instanceof Error ? e.message : String(e) }, true);
}

/** 利用者のセッションを開く（登録待ちなら、その旨を返す）。 */
async function openFor(d: McpDeps, caller: Caller, deadlineMs: number) {
  const event = auditEvent("LOGIN", "MCP");
  return audited(d.account, event, async () => {
    // 遅い監査開始から戻っても、期限切れならログインを始めない。
    checkDeadline(deadlineMs);
    const result = await loginFor(d, caller, deadlineMs);
    if (result.login.kind === "session") auditSession(event, result.login.session);
    else auditFailure(event, result.login.kind === "registration" ? "REGISTRATION_PENDING" : "LOGIN_REJECTED");
    return result;
  });
}

async function loginFor(d: McpDeps, caller: Caller, deadlineMs: number) {
  const key = await mcpSessionKey(caller.subject, caller.clientId);
  // アクセストークンの sub は Better Auth の利用者のID。外部ID（OIDCなら IdP の (iss, sub)）に読み替える。
  let id;
  try {
    id = await externalIdOf(d.auth, caller.subject);
  } catch (e) {
    if (!(e instanceof OidcIdentityError)) throw e;
    return { key, login: { kind: "rejected" as const, reason: "OIDC_ISSUER_MISMATCH" } };
  }
  checkDeadline(deadlineMs);
  const r = await fromAccount(() => d.account.login(key, id, caller.name));
  return { key, login: r };
}

function buildServer(d: McpDeps, authInfo: AuthInfo | undefined): McpServer {
  const server = new McpServer({ name: "shirokumalh", version: "0.0.0" });

  async function timedTool(
    operationId: string | undefined,
    work: (deadlineMs: number) => Promise<ReturnType<typeof text>>,
  ) {
    try {
      return await withDeadline(work, MCP_DEADLINE_MS);
    } catch (e) {
      return failure(e, operationId);
    }
  }

  const limits = ` Results are limited to ${MCP_MAX_ROWS} rows, ${MCP_MAX_COLUMNS} columns, ${MCP_MAX_BYTES} bytes of text and ${MCP_DEADLINE_MS} ms per tool call. Check truncated for omissions.`;
  server.registerTool(
    "whoami",
    {
      title: "Who am I",
      description: "Show the ShirokumaLH user, role, warehouse and token scopes of this connection." + limits,
      inputSchema: z.object({}),
    },
    () => timedTool(undefined, async deadlineMs => {
      const caller = callerOf(authInfo);
      checkDeadline(deadlineMs);
      const { login } = await openFor(d, caller, deadlineMs);
      checkDeadline(deadlineMs);
      const base = { client_id: caller.clientId, scopes: caller.scopes, capabilities: caller.allowed };
      if (login.kind === "session") return text({ ...login.session, ...base });
      if (login.kind === "registration") {
        return text({ registration: login.registration, ...base, message: "Registration is pending. Ask an administrator." });
      }
      return text({ code: "LOGIN_REJECTED", reason: login.reason }, true);
    }),
  );

  async function execute({ sql, warehouse_id, operation_id, deadlineMs }: {
    sql: string; warehouse_id?: string | undefined; operation_id?: string | undefined; deadlineMs: number;
  }) {
    try {
      const caller = callerOf(authInfo);
      checkDeadline(deadlineMs);
      const { key, login } = await openFor(d, caller, deadlineMs);
      // 遅いログインから復帰しても、期限切れなら SQL を始めない。
      checkDeadline(deadlineMs);
      if (login.kind !== "session") {
        return text({ code: "OBJECT_NOT_FOUND", message: "User does not exist (registration may be pending)." }, true);
      }
      const res = await runStatement(d, key, sql, {
        route: "MCP",
        session: login.session,
        allowed: caller.allowed,
        deadlineMs,
        ...(warehouse_id === undefined ? {} : { warehouseId: warehouse_id }),
        ...(operation_id === undefined ? {} : { operationId: operation_id }),
      });
      checkDeadline(deadlineMs);
      const result = await decodeResult(res);
      checkDeadline(deadlineMs);
      const body = result.code === "STATEMENT_TIMEOUT" && operation_id !== undefined && isOperationId(operation_id)
        ? { ...result, operation_id }
        : result;
      const response = text(body, !res.ok);
      checkDeadline(deadlineMs);
      return response;
    } catch (e) {
      return failure(e, operation_id);
    }
  }

  const egress = " Stage 2 SQL (streams, tasks, tags and AI functions) uses the same single-statement path and normal permissions; AI functions in SELECT additionally require the sql:egress scope and the model and table privileges. Scope denials return INSUFFICIENT_PRIVILEGES and are not sent to a model.";
  server.registerTool("describe_object", {
    title: "Describe object",
    description: "Run DESCRIBE on one visible object. Supply exact name parts in catalog case." + limits,
    inputSchema: describeInput,
  }, args => timedTool(undefined, deadlineMs => execute({ sql: describeSql(args), deadlineMs })));
  server.registerTool("list_objects", {
    title: "List objects",
    description: "Run SHOW for objects visible to the current role. Uses the current context unless scoped." + limits,
    inputSchema: listInput,
  }, args => timedTool(undefined, deadlineMs => execute({ sql: listSql(args), deadlineMs })));
  server.registerTool("explain", {
    title: "Explain query",
    description: "Show the permitted plan for a query in text (default) or JSON. Requires a warehouse. AI functions in the query also require the sql:egress scope." + limits,
    inputSchema: explainInput,
  }, args => timedTool(undefined, deadlineMs => execute({ sql: explainSql(args), deadlineMs })));
  server.registerTool("query_history", {
    title: "Query history",
    description: "Show recent queries visible to the current role over the last seven days. Requires a warehouse." + limits,
    inputSchema: historyInput,
  }, args => timedTool(undefined, deadlineMs => execute({ sql: historySql(args), deadlineMs })));

  server.registerTool(
    "run_sql",
    {
      title: "Run SQL",
      description:
        "Run one SQL statement. Statements that need more than the token scope allows (read/write/admin/egress) are rejected. " +
        "For ALTER TABLE column changes (ADD, DROP, RENAME, widening types, SET/DROP NOT NULL), column-defined CREATE TABLE and CREATE TABLE LIKE (both including OR REPLACE), CREATE TABLE ... AS SELECT (also with OR REPLACE or IF NOT EXISTS), TRUNCATE TABLE, single-table DELETE FROM ... [WHERE ...] without USING, single-table UPDATE ... SET ... [WHERE ...] without FROM, INSERT INTO ... VALUES, INSERT INTO ... SELECT and control-plane writes (GRANT, CREATE USER, DROP, ...), pass a UUIDv7 operation_id you keep: calling again with the same " +
        "operation_id returns the first result instead of running the statement twice, and SHOW OPERATIONS ID = '<id>' reports its state. " +
        "On STATEMENT_TIMEOUT, keep the same operation_id and check SHOW OPERATIONS ID = '<id>' instead of resending with a different operation_id." +
        egress + limits,
      inputSchema: z.object({
        sql: z.string().min(1).max(100_000),
        warehouse_id: z
          .string()
          .regex(/^[0-9a-f]{32}$/)
          .optional()
          .describe("The warehouse_id from a previous result (optional; the session's warehouse is used otherwise)."),
        operation_id: z.string().uuid().optional(),
      }),
    },
    args => timedTool(args.operation_id, deadlineMs => execute({ ...args, deadlineMs })),
  );

  return server;
}

/**
 * `/mcp` の入口。Better Authの設定ごとに1つ作って使い回す。要求ごとの依存（DOへの入口など）は、呼び出しの引数で渡す。
 *
 * 依存を入口の外の変数で共有してはいけない。Workersでは、DOへの入口（stub）はそれを作った要求の中でしか使えない。
 * 共有すると、同時に来た別の要求の入口を使い、`Cannot perform I/O on behalf of a different request` で失敗する
 * （計画08【本番】の予行、2026-12-02）。そこで、検証の後に作る `authInfo` に、その要求の依存を結び付ける。
 */
export function createMcpRoute(auth: Auth, resource: string): (request: Request, deps: McpDeps) => Promise<Response> {
  const depsOf = new WeakMap<AuthInfo, McpDeps>();
  const handler = createMcpHandler(
    (ctx) => {
      const d = ctx.authInfo === undefined ? undefined : depsOf.get(ctx.authInfo);
      if (d === undefined) throw new Error("MCP request without its dependencies");
      return buildServer(d, ctx.authInfo);
    },
    { legacy: "reject", responseMode: "json" },
  );
  return (request, deps) =>
    requireMcpAuth(
      auth,
      (req, claims) => {
        const scopes = scopeList(claims.scope);
        const clientId = typeof claims.client_id === "string" ? claims.client_id : typeof claims.azp === "string" ? claims.azp : "";
        const authInfo: AuthInfo = {
          token: "",
          clientId,
          scopes,
          ...(typeof claims.exp === "number" ? { expiresAt: claims.exp } : {}),
          extra: { subject: claims.sub, name: typeof claims.name === "string" ? claims.name : null },
        };
        depsOf.set(authInfo, deps);
        return handler.fetch(req, { authInfo });
      },
      // MCPを使うには、少なくとも読み取りのスコープが要る（書込・管理・外部送信は、文ごとに能力で判定する）。
      { resource, requiredScopes: ["sql:read"] },
    )(request);
}
