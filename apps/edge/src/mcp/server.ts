// MCPサーバー（段階0の計画08）。公式MCP TypeScript SDK v2（`@modelcontextprotocol/server`）で、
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
//
// セッション: MCPのクライアント（`client_id`）と利用者（`sub`）の組ごとに、Account DOのセッションを1つ開いて使い続ける
// （`USE ROLE` などは次の呼び出しにも残る）。
import { requireMcpAuth } from "@better-auth/mcp";
import { type AuthInfo, McpServer, createMcpHandler } from "@modelcontextprotocol/server";
import { z } from "zod";
import type { Auth } from "../auth/auth";
import { capabilitiesOf, scopeList } from "../auth/scopes";
import type { Capability } from "../core/types";
import { CoreFailure } from "../core/wasm";
import { type StatementDeps, fromAccount, runStatement } from "../statement";
import { decodeResult } from "./result";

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
    content: [{ type: "text" as const, text: typeof value === "string" ? value : JSON.stringify(value) }],
    ...(isError ? { isError: true } : {}),
  };
}

function failure(e: unknown) {
  if (e instanceof CoreFailure) return text({ code: e.code, sqlstate: e.sqlstate, message: e.message }, true);
  return text({ code: "INTERNAL_ERROR", message: e instanceof Error ? e.message : String(e) }, true);
}

/** 利用者のセッションを開く（登録待ちなら、その旨を返す）。 */
async function openFor(d: McpDeps, caller: Caller) {
  const key = await mcpSessionKey(caller.subject, caller.clientId);
  const r = await fromAccount(() => d.account.login(key, caller.subject, caller.name));
  return { key, login: r };
}

function buildServer(d: McpDeps, authInfo: AuthInfo | undefined): McpServer {
  const server = new McpServer({ name: "shirokumalh", version: "0.0.0" });

  server.registerTool(
    "whoami",
    {
      title: "Who am I",
      description: "Show the ShirokumaLH user, role, warehouse and token scopes of this connection.",
      inputSchema: z.object({}),
    },
    async () => {
      try {
        const caller = callerOf(authInfo);
        const { login } = await openFor(d, caller);
        const base = { client_id: caller.clientId, scopes: caller.scopes, capabilities: caller.allowed };
        if (login.kind === "session") return text({ ...login.session, ...base });
        if (login.kind === "registration") {
          return text({ registration: login.registration, ...base, message: "Registration is pending. Ask an administrator." });
        }
        return text({ code: "LOGIN_REJECTED", reason: login.reason }, true);
      } catch (e) {
        return failure(e);
      }
    },
  );

  server.registerTool(
    "run_sql",
    {
      title: "Run SQL",
      description:
        "Run one SQL statement. Statements that need more than the token scope allows (read/write/admin/egress) are rejected.",
      inputSchema: z.object({
        sql: z.string().min(1).max(100_000),
        warehouse: z.string().min(1).max(255).optional(),
      }),
    },
    async ({ sql, warehouse }) => {
      try {
        const caller = callerOf(authInfo);
        const { key, login } = await openFor(d, caller);
        if (login.kind !== "session") {
          return text({ code: "OBJECT_NOT_FOUND", message: "User does not exist (registration may be pending)." }, true);
        }
        const res = await runStatement(d, key, sql, {
          allowed: caller.allowed,
          ...(warehouse === undefined ? {} : { warehouse }),
        });
        const result = await decodeResult(res);
        return text(result, !res.ok);
      } catch (e) {
        return failure(e);
      }
    },
  );

  return server;
}

/**
 * `/mcp` の入口。Better Authの設定ごとに1つ作って使い回す（`requireMcpAuth` は署名の鍵を覚えておく）。
 * `current` は要求ごとの依存（DOへの入口など）を返す。
 */
export function createMcpRoute(auth: Auth, resource: string, current: () => McpDeps): (request: Request) => Promise<Response> {
  const handler = createMcpHandler((ctx) => buildServer(current(), ctx.authInfo), { legacy: "reject", responseMode: "json" });
  return requireMcpAuth(
    auth,
    (request, claims) => {
      const scopes = scopeList(claims.scope);
      const clientId = typeof claims.client_id === "string" ? claims.client_id : typeof claims.azp === "string" ? claims.azp : "";
      const authInfo: AuthInfo = {
        token: "",
        clientId,
        scopes,
        ...(typeof claims.exp === "number" ? { expiresAt: claims.exp } : {}),
        extra: { subject: claims.sub, name: typeof claims.name === "string" ? claims.name : null },
      };
      return handler.fetch(request, { authInfo });
    },
    // MCPを使うには、少なくとも読み取りのスコープが要る（書込・管理・外部送信は、文ごとに能力で判定する）。
    { resource, requiredScopes: ["sql:read"] },
  );
}
