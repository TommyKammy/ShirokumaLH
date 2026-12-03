// 両ターゲットの共通の契約テスト（段階0の計画09）。同じ手順を、HTTPだけで、Workers版（wrangler dev）と
// ネイティブ版（Node）のエッジに流し、同じ結果（行・エラーコード・HTTPステータス）になることを確かめる。
//
//   SHIROKUMA_CONTRACT_URL=http://localhost:8799 pnpm --filter @shirokumalh/contracts test
//
// 前提: エッジは開発用の設定（ALLOW_SIGNUP=1、ALLOW_DEV_SESSIONS=1、FIRST_ADMIN=dev）で、ネイティブ版のエンジン
// （crates/server）につながっていること。Workers版は ENGINE_URL でつなぐ（docs/measurements/09-native-edge-contracts.md）。
// 名前は実行ごとに変える（エッジの記録とカタログは実行をまたいで残る）。
// SHIROKUMA_CONTRACT_OUT を与えると、手順ごとの結果をJSONで書く（2つのターゲットの結果を突き合わせる）。
// 本番（計画09【本番】、scripts/contracts-prod.sh）: Cloudflare Accessの後ろのエッジには、SHIROKUMA_ACCESS_TOKEN を
// `cf-access-token` で付けて送る。Containerの起動を待つので、SHIROKUMA_CONTRACT_TIMEOUT_MS で全体の時間の上限を延ばす。
import { writeFileSync } from "node:fs";
import { tableFromIPC } from "apache-arrow";
import { describe, expect, it } from "vitest";

const BASE = process.env.SHIROKUMA_CONTRACT_URL;
const OUT = process.env.SHIROKUMA_CONTRACT_OUT;
const RUN = Date.now().toString(36).toUpperCase();
const ACCESS = process.env.SHIROKUMA_ACCESS_TOKEN;
const TIMEOUT = Number(process.env.SHIROKUMA_CONTRACT_TIMEOUT_MS ?? "120000");

/** すべての要求の共通の頭（Accessのトークンがあれば付ける）。 */
function base(headers: Record<string, string> = {}): Record<string, string> {
  return ACCESS ? { "cf-access-token": ACCESS, ...headers } : headers;
}

interface Step {
  step: string;
  status: number;
  code?: string;
  route?: string | null;
  rows?: unknown[][];
}

/** 結果を、ターゲットによらない形にする（版の数や時刻は比べない）。 */
async function normalize(step: string, res: Response): Promise<Step> {
  const type = res.headers.get("content-type") ?? "";
  if (type.startsWith("application/vnd.apache.arrow.stream")) {
    const table = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
    const rows: unknown[][] = [];
    for (let i = 0; i < table.numRows; i++) {
      rows.push(table.schema.fields.map((_, j) => {
        const v = table.getChildAt(j)?.get(i);
        return typeof v === "bigint" ? Number(v) : v;
      }));
    }
    return { step, status: res.status, route: res.headers.get("x-shirokuma-route"), rows };
  }
  const body = (await res.json().catch(() => ({}))) as { code?: string; route?: string; rows?: unknown[][] };
  const out: Step = { step, status: res.status };
  if (body.code !== undefined) out.code = body.code;
  if (body.route !== undefined) out.route = body.route;
  return out;
}

const transcript: Step[] = [];

async function post(path: string, body: unknown, headers: Record<string, string> = {}): Promise<Response> {
  return fetch(`${BASE}${path}`, {
    method: "POST",
    headers: base({ "content-type": "application/json", origin: BASE ?? "", ...headers }),
    body: JSON.stringify(body),
  });
}

function sqlAs(token: string) {
  return async (step: string, sql: string): Promise<Step> => {
    const s = await normalize(step, await post("/v1/sql", { sql }, { authorization: `Bearer ${token}` }));
    transcript.push(s);
    return s;
  };
}

describe.skipIf(BASE === undefined)("エッジの契約（計画09）", () => {
  it("ログイン → USE → CREATE・GRANT → SQL → ポリシー → REVOKE → 拒否", { timeout: TIMEOUT }, async () => {
    expect((await fetch(`${BASE}/healthz`, { headers: base() })).status).toBe(200);

    // 開発用の管理者のセッション。
    const adminRes = await post("/v1/sessions", { user: "ADMIN" });
    expect(adminRes.status).toBe(201);
    const admin = sqlAs(((await adminRes.json()) as { token: string }).token);
    const adminToken = (await (await post("/v1/sessions", { user: "ADMIN" })).json()) as { token: string };

    // ログイン: Better Authで登録した人を、SQLの利用者に結び付けてから、ログインのクッキーでセッションを開く。
    const name = `C${RUN}`;
    const email = `${name.toLowerCase()}@example.com`;
    const password = "contract test password";
    const signUp = await post("/api/auth/sign-up/email", { email, password, name });
    expect(signUp.status).toBe(200);
    const userId = ((await signUp.json()) as { user: { id: string } }).user.id;
    expect((await admin("use role", "USE ROLE ACCOUNTADMIN")).status).toBe(200);
    expect((await admin("create role", `CREATE ROLE r_${RUN}`)).status).toBe(200);
    const link = await post(
      "/v1/dev/users",
      { name, subject: userId, default_role: `R_${RUN}`, no_secondary_roles: true },
      { authorization: `Bearer ${adminToken.token}` },
    );
    expect(link.status).toBe(201);
    expect((await admin("grant role to user", `GRANT ROLE r_${RUN} TO USER ${name}`)).status).toBe(200);
    const signIn = await post("/api/auth/sign-in/email", { email, password });
    expect(signIn.status).toBe(200);
    const cookie = signIn.headers.getSetCookie().map((c) => c.split(";")[0]).join("; ");
    const login = await fetch(`${BASE}/v1/sessions`, { method: "POST", headers: base({ cookie, origin: BASE ?? "" }) });
    expect(login.status).toBe(201);
    const userSession = (await login.json()) as { token: string; session: { user: string; role: string } };
    expect(userSession.session).toMatchObject({ user: name, role: `R_${RUN}` });
    const user = sqlAs(userSession.token);

    // CREATE・GRANT（管理者）
    const setup = [
      `CREATE WAREHOUSE wh_${RUN}`,
      `USE WAREHOUSE wh_${RUN}`,
      `CREATE DATABASE db_${RUN}`,
      `CREATE SCHEMA db_${RUN}.s`,
      `USE SCHEMA db_${RUN}.s`,
      "CREATE TABLE people (id INT, email VARCHAR)",
      "CREATE MASKING POLICY hide AS (v VARCHAR) RETURNS VARCHAR -> CASE WHEN CURRENT_ROLE() = 'ACCOUNTADMIN' THEN v ELSE '***' END",
      `GRANT USAGE ON WAREHOUSE wh_${RUN} TO ROLE r_${RUN}`,
      `GRANT USAGE ON DATABASE db_${RUN} TO ROLE r_${RUN}`,
      `GRANT USAGE ON SCHEMA db_${RUN}.s TO ROLE r_${RUN}`,
      `GRANT SELECT ON TABLE db_${RUN}.s.people TO ROLE r_${RUN}`,
    ];
    for (const q of setup) expect((await admin(q.replaceAll(RUN, "<run>"), q)).status, q).toBe(200);
    const insert = await admin("insert", "INSERT INTO people VALUES (1, 'a@example.com'), (2, 'b@example.com')");
    expect(insert).toMatchObject({ status: 200, route: "warehouse", rows: [[2]] });

    // SQL（利用者）: USE ROLE／USE WAREHOUSE → 読める。
    expect((await user("user use role", `USE ROLE r_${RUN}`)).status).toBe(200);
    expect((await user("user use warehouse", `USE WAREHOUSE wh_${RUN}`)).status).toBe(200);
    const read = await user("user select", `SELECT id, email FROM db_${RUN}.s.people ORDER BY id`);
    expect(read).toMatchObject({ status: 200, route: "warehouse", rows: [[1, "a@example.com"], [2, "b@example.com"]] });

    // ポリシーの適用: マスキングポリシーを付けると、利用者には伏せた値、管理者には元の値。
    expect((await admin("set masking policy", "ALTER TABLE people MODIFY COLUMN email SET MASKING POLICY hide")).status).toBe(200);
    expect(await user("user select masked", `SELECT id, email FROM db_${RUN}.s.people ORDER BY id`)).toMatchObject({
      status: 200,
      rows: [[1, "***"], [2, "***"]],
    });
    expect(await admin("admin select unmasked", "SELECT id, email FROM people ORDER BY id")).toMatchObject({
      status: 200,
      rows: [[1, "a@example.com"], [2, "b@example.com"]],
    });

    // 権限のない文と、誤りの形（エラーコードとHTTPステータス）。
    expect(await user("user ddl", `CREATE DATABASE nope_${RUN}`)).toMatchObject({ status: 403, code: "INSUFFICIENT_PRIVILEGES" });
    expect(await user("syntax error", "SELEC 1")).toMatchObject({ status: 400, code: "SYNTAX_ERROR" });
    expect(await user("missing table", `SELECT * FROM db_${RUN}.s.missing`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    const noSession = await normalize("no session", await post("/v1/sql", { sql: "SELECT 1" }, { authorization: "Bearer nope" }));
    transcript.push(noSession);
    expect(noSession).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });

    // REVOKE → 拒否（REVOKE が成功を返した後の文は、エンジンに届く前に拒否される）。
    expect((await admin("revoke", `REVOKE SELECT ON TABLE db_${RUN}.s.people FROM ROLE r_${RUN}`)).status).toBe(200);
    const denied = await user("user select after revoke", `SELECT id, email FROM db_${RUN}.s.people ORDER BY id`);
    expect(denied).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect((await admin("revoke warehouse", `REVOKE USAGE ON WAREHOUSE wh_${RUN} FROM ROLE r_${RUN}`)).status).toBe(200);
    expect(await user("user select without warehouse", "SELECT 1")).toMatchObject({ status: 400, code: "NO_CURRENT_WAREHOUSE" });

    if (OUT !== undefined) writeFileSync(OUT, `${JSON.stringify(transcript, null, 2)}\n`);
  });
});
