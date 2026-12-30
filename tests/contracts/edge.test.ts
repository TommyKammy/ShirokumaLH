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
import { afterAll, describe, expect, it } from "vitest";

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
  /** 制御プレーンの結果（JSON）の列の名前。記録（突き合わせ）には残さない。 */
  columns?: string[];
}

/** 結果の行を、列の名前で選んだ値の並びにする（列の位置に頼らない）。 */
function pick(s: Step, ...names: string[]): unknown[][] | undefined {
  const at = names.map((n) => {
    const i = s.columns?.indexOf(n) ?? -1;
    if (i < 0) throw new Error(`${s.step}: no column ${n} in ${JSON.stringify(s.columns)}`);
    return i;
  });
  return s.rows?.map((r) => at.map((i) => r[i]));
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

/**
 * 利用者のトークンで文を送る。返す値には制御プレーンの結果（JSON）の行も入れる。記録（突き合わせ）に行を残すのは
 * `keepRows` を付けた手順だけ（実行ごとに変わる名前やIDを含まない結果に限る）。
 */
function sqlAs(token: string) {
  return async (step: string, sql: string, keepRows = false): Promise<Step> => {
    const res = await post("/v1/sql", { sql }, { authorization: `Bearer ${token}` });
    const type = res.headers.get("content-type") ?? "";
    if (type.startsWith("application/json")) {
      const body = (await res.json()) as { code?: string; route?: string; rows?: unknown[][]; columns?: { name: string }[] };
      const s: Step = { step, status: res.status };
      if (body.code !== undefined) s.code = body.code;
      if (body.route !== undefined) s.route = body.route;
      transcript.push(keepRows && body.rows !== undefined ? { ...s, rows: body.rows } : s);
      if (body.rows === undefined) return s;
      return { ...s, rows: body.rows, columns: body.columns?.map((c) => c.name) ?? [] };
    }
    const s = await normalize(step, res);
    transcript.push(s);
    return s;
  };
}

/** Better Authのクッキーで、SQLのセッションを開き直す（ログイン時の既定値の適用を見る）。 */
interface Opened {
  status: number;
  token?: string;
  session?: Record<string, unknown>;
  registration?: string;
}

async function openSession(cookie: string): Promise<Opened> {
  const res = await fetch(`${BASE}/v1/sessions`, { method: "POST", headers: base({ cookie, origin: BASE ?? "" }) });
  const body = (await res.json().catch(() => ({}))) as Omit<Opened, "status">;
  return { status: res.status, ...body };
}

/** `SHOW PARAMETERS` の結果から、1つのパラメータの（値、場所）を取り出す。 */
function param(s: Step, key: string): [unknown, unknown] | undefined {
  const row = s.rows?.find((r) => r[0] === key);
  return row === undefined ? undefined : [row[1], row[3]];
}

/** 新しい操作ID（UUIDv7。先頭48ビットがミリ秒の時刻）。 */
function uuid7(): string {
  const b = crypto.getRandomValues(new Uint8Array(16));
  let ms = Date.now();
  for (let i = 5; i >= 0; i--) {
    b[i] = ms % 256;
    ms = Math.floor(ms / 256);
  }
  b[6] = ((b[6] ?? 0) & 0x0f) | 0x70;
  b[8] = ((b[8] ?? 0) & 0x3f) | 0x80;
  const h = Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
}

/** 操作IDを付けて文を送る（記録には状態とエラーコードだけを残す。IDと時刻は実行ごとに変わる）。 */
async function sqlWithOperation(token: string, step: string, sql: string, operationId: string) {
  const res = await post("/v1/sql", { sql, operation_id: operationId }, { authorization: `Bearer ${token}` });
  const body = (await res.json().catch(() => ({}))) as { code?: string; operation?: string; rows?: unknown[][] };
  const s: Step = body.code === undefined ? { step, status: res.status } : { step, status: res.status, code: body.code };
  transcript.push(s);
  return { ...s, operation: body.operation, rows: body.rows };
}

describe.skipIf(BASE === undefined)("エッジの契約（計画09）", () => {
  it("ログイン → USE → CREATE・GRANT → SQL → ポリシー → REVOKE → 拒否", { timeout: TIMEOUT }, async () => {
    expect((await fetch(`${BASE}/healthz`, { headers: base() })).status).toBe(200);

    // 開発用の管理者のセッション。
    const adminRes = await post("/v1/sessions", { user: "ADMIN" });
    expect(adminRes.status).toBe(201);
    const adminToken = ((await adminRes.json()) as { token: string }).token;
    const admin = sqlAs(adminToken);

    // ログイン（段階1Aの1A-01）: Better Authで登録した人は、まず「登録待ち」になる（SQLの権限なし）。管理者が
    // SHOW REGISTRATIONS で確かめ、CREATE USER ... FROM REGISTRATION で結び付けてから、ログインのクッキーでセッションを開く。
    const name = `C${RUN}`;
    const email = `${name.toLowerCase()}@example.com`;
    const password = "contract test password";
    const signUp = await post("/api/auth/sign-up/email", { email, password, name });
    expect(signUp.status).toBe(200);
    const signIn = await post("/api/auth/sign-in/email", { email, password });
    expect(signIn.status).toBe(200);
    const cookie = signIn.headers.getSetCookie().map((c) => c.split(";")[0]).join("; ");
    const pending = await openSession(cookie);
    expect(pending.status).toBe(202);
    const registration = pending.registration ?? "";
    expect(registration).toMatch(/^[0-9a-f]{32}$/);
    // 結び付けるまでは、何度ログインしても同じ登録待ち（1件にまとめる）。
    expect((await openSession(cookie)).registration).toBe(registration);

    expect((await admin("use role", "USE ROLE ACCOUNTADMIN")).status).toBe(200);
    const regs = await admin("show registrations", "SHOW REGISTRATIONS");
    expect(regs.status).toBe(200);
    expect(regs.rows?.find((r) => r[0] === registration)?.[1]).toBe(name);
    expect((await admin("create role", `CREATE ROLE r_${RUN}`)).status).toBe(200);
    expect(await admin("create user from unknown registration", `CREATE USER ${name} FROM REGISTRATION '${"0".repeat(32)}'`)).toMatchObject({
      status: 404,
      code: "OBJECT_NOT_FOUND",
    });
    expect(
      (
        await admin(
          "create user from registration",
          `CREATE USER ${name} DEFAULT_ROLE = r_${RUN} DEFAULT_SECONDARY_ROLES = () FROM REGISTRATION '${registration}'`,
        )
      ).status,
    ).toBe(200);
    expect((await admin("grant role to user", `GRANT ROLE r_${RUN} TO USER ${name}`)).status).toBe(200);
    const login = await openSession(cookie);
    expect(login.status).toBe(201);
    expect(login.session).toMatchObject({ user: name, role: `R_${RUN}` });
    const userToken = login.token ?? "";
    const user = sqlAs(userToken);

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

    // セッションの文脈（段階1Aの1A-01）: ログイン時に利用者の既定値を当てる。
    expect(
      (await admin("alter user defaults", `ALTER USER ${name} SET DEFAULT_WAREHOUSE = wh_${RUN} DEFAULT_NAMESPACE = db_${RUN}.s`)).status,
    ).toBe(200);
    const withDefaults = await openSession(cookie);
    expect(withDefaults.status).toBe(201);
    expect(withDefaults.session).toMatchObject({ role: `R_${RUN}`, warehouse: `WH_${RUN}`, database: `DB_${RUN}`, schema: "S" });

    // 表示権限は SQL セッションの現在の有効ロールと、作成に使える主ロールで区別する。
    const snapshot = async (token: string) => {
      const res = await fetch(`${BASE}/v1/session`, { headers: base({ authorization: `Bearer ${token}` }) });
      expect(res.status).toBe(200);
      expect(res.headers.get("cache-control")).toBe("no-store");
      return res.json();
    };
    expect(await snapshot(adminToken)).toMatchObject({
      active_roles: expect.arrayContaining(["ACCOUNTADMIN"]),
      create_privileges: expect.arrayContaining(["CREATE WAREHOUSE", "CREATE USER"]),
      has_policy: true,
    });
    expect(await snapshot(withDefaults.token!)).toMatchObject({
      user: name, role: `R_${RUN}`, secondary_roles: "NONE", create_privileges: [],
      warehouses: expect.arrayContaining([expect.objectContaining({
        name: `WH_${RUN}`, privileges: ["USAGE"],
      })]),
    });

    // 主ロール: 付与されていないロールの USE ROLE は、ないロールと同じエラー（セッションの主ロールは変わらない）。
    expect(await user("user use role not granted", "USE ROLE ACCOUNTADMIN")).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect(await user("user use role missing", `USE ROLE nope_${RUN}`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });

    // セカンダリロール: 付与されたロールだけを有効にできる。付与されていないロールは、ないロールと同じエラー。
    expect((await user("user use secondary roles", `USE SECONDARY ROLES r_${RUN}`)).status).toBe(200);
    expect(await user("user use secondary roles not granted", "USE SECONDARY ROLES ACCOUNTADMIN")).toMatchObject({
      status: 404,
      code: "OBJECT_NOT_FOUND",
    });
    expect((await user("user use secondary roles none", "USE SECONDARY ROLES NONE")).status).toBe(200);

    // パラメータの優先順位: セッション > ユーザー > アカウント > 既定値（仕様書 §5.2）。
    // アカウントの値は実行をまたいで残るので、失敗しても必ず外す。
    const showTz = async (step: string) => param(await user(step, "SHOW PARAMETERS LIKE 'TIMEZONE'", true), "TIMEZONE");
    expect(await showTz("timezone default")).toEqual(["UTC", ""]);
    try {
      expect((await admin("alter account timezone", "ALTER ACCOUNT SET TIMEZONE = 'Asia/Tokyo'")).status).toBe(200);
      expect(await showTz("timezone account")).toEqual(["Asia/Tokyo", "ACCOUNT"]);
      expect((await admin("alter user timezone", `ALTER USER ${name} SET TIMEZONE = 'Europe/Paris'`)).status).toBe(200);
      expect(await showTz("timezone user")).toEqual(["Europe/Paris", "USER"]);
      expect((await user("alter session timezone", "ALTER SESSION SET TIMEZONE = 'America/New_York'")).status).toBe(200);
      expect(await showTz("timezone session")).toEqual(["America/New_York", "SESSION"]);
      expect((await user("alter session unset", "ALTER SESSION UNSET TIMEZONE")).status).toBe(200);
      expect(await showTz("timezone after session unset")).toEqual(["Europe/Paris", "USER"]);
      // 誤りは何も変えない。ALTER ACCOUNT は管理者だけ。
      expect(await user("alter session invalid", "ALTER SESSION SET QUERY_TAG = 'x' ROWS_PER_RESULTSET = -1")).toMatchObject({
        status: 400,
        code: "INVALID_PARAMETER_VALUE",
      });
      expect(param(await user("query tag unchanged", "SHOW PARAMETERS LIKE 'QUERY_TAG'", true), "QUERY_TAG")).toEqual(["", ""]);
      expect(await user("user alter account", "ALTER ACCOUNT SET TIMEZONE = 'UTC'")).toMatchObject({
        status: 403,
        code: "INSUFFICIENT_PRIVILEGES",
      });
    } finally {
      await admin("alter account unset timezone", "ALTER ACCOUNT UNSET TIMEZONE");
    }
    expect(await showTz("timezone after account unset")).toEqual(["Europe/Paris", "USER"]);

    // SQL（利用者）: USE ROLE／USE WAREHOUSE → 読める。
    expect((await user("user use role", `USE ROLE r_${RUN}`)).status).toBe(200);
    expect((await user("user use warehouse", `USE WAREHOUSE wh_${RUN}`)).status).toBe(200);
    const read = await user("user select", `SELECT id, email FROM db_${RUN}.s.people ORDER BY id`);
    expect(read).toMatchObject({ status: 200, route: "warehouse", rows: [[1, "a@example.com"], [2, "b@example.com"]] });

    // 同じSELECTでも実行ごとに別のIDを受け取り、どちらの応答もArrowの末尾まで読める。
    const queryIds = new Set<string>();
    for (let attempt = 0; attempt < 2; attempt++) {
      const res = await post("/v1/sql", {
        sql: `SELECT CAST(id AS BIGINT) AS "person_id" FROM db_${RUN}.s.people ORDER BY id`,
      }, { authorization: `Bearer ${userToken}` });
      expect(res.status).toBe(200);
      expect(res.headers.get("content-type")).toContain("application/vnd.apache.arrow.stream");
      const queryId = res.headers.get("x-shirokuma-query-id");
      expect(queryId).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
      queryIds.add(queryId!);
      const result = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
      expect(result.schema.fields.map((field) => [field.name, String(field.type)])).toEqual([["person_id", "Int64"]]);
      expect(Array.from(result.getChildAt(0)!)).toEqual([1n, 2n]);
    }
    expect(queryIds.size).toBe(2);

    expect((await user("limit result rows", "ALTER SESSION SET ROWS_PER_RESULTSET = 1")).status).toBe(200);
    expect((await user("limited ordered result", `SELECT id FROM db_${RUN}.s.people ORDER BY id`)).rows).toEqual([[1]]);
    expect((await user("unset result row limit", "ALTER SESSION UNSET ROWS_PER_RESULTSET")).status).toBe(200);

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

    // 利用者とロール（段階1Aの1A-02の1）: 外部IDを直接与える作成、SHOW USERS・DESCRIBE USER、改名、SHOW ROLES。
    // 管理の権限のない利用者には、ほかの利用者は見えない（ない利用者と同じエラー）。
    const ext = (subject: string) => `EXTERNAL_ID = (ISSUER = 'https://contract.example.test' SUBJECT = '${subject}-${RUN.toLowerCase()}')`;
    expect((await admin("create user with external id", `CREATE USER u_${RUN} ${ext("u")} DISPLAY_NAME = 'U'`)).status).toBe(200);
    expect(await admin("create user with a linked external id", `CREATE USER u2_${RUN} ${ext("u")}`)).toMatchObject({ code: "OBJECT_ALREADY_EXISTS" });
    expect((await admin("show users", `SHOW USERS LIKE 'U_${RUN}'`)).rows).toHaveLength(1);
    expect((await admin("describe user", `DESCRIBE USER u_${RUN}`)).status).toBe(200);
    expect((await admin("rename user", `ALTER USER u_${RUN} RENAME TO v_${RUN}`)).status).toBe(200);
    expect(await admin("describe renamed user", `DESCRIBE USER u_${RUN}`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect(await user("user describe other user", `DESCRIBE USER v_${RUN}`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect((await user("user show users", "SHOW USERS")).rows).toHaveLength(0);
    expect((await user("user show roles", `SHOW ROLES LIKE 'R_${RUN}'`)).rows).toHaveLength(1);
    expect((await admin("create role to rename", `CREATE ROLE rr_${RUN}`)).status).toBe(200);
    expect((await admin("rename role", `ALTER ROLE rr_${RUN} RENAME TO rs_${RUN}`)).status).toBe(200);
    expect((await admin("show renamed role", `SHOW ROLES LIKE 'RS_${RUN}'`)).rows).toHaveLength(1);
    expect(await admin("rename system role", "ALTER ROLE SYSADMIN RENAME TO S")).toMatchObject({ code: "SYSTEM_OBJECT_PROTECTED" });
    expect((await admin("drop renamed role", `DROP ROLE rs_${RUN}`)).status).toBe(200);
    expect((await admin("drop renamed user", `DROP USER v_${RUN}`)).status).toBe(200);

    // ウェアハウスの属性と改名（段階1Aの1A-02の2）。属性の変更は MODIFY、改名は OWNERSHIP。起動・停止は下の
    // 「仕様書 §6.3」、中断は1A-03のステップ2。
    expect((await admin("alter warehouse set", `ALTER WAREHOUSE wh_${RUN} SET AUTO_SUSPEND = 120 COMMENT = 'contract'`)).status).toBe(200);
    const warehouses = await admin("show altered warehouse", `SHOW WAREHOUSES LIKE 'WH_${RUN}'`);
    expect(pick(warehouses, "auto_suspend", "comment")).toEqual([[120, "contract"]]);
    expect(await admin("alter warehouse size not available", `ALTER WAREHOUSE wh_${RUN} SET WAREHOUSE_SIZE = LARGE`)).toMatchObject({
      code: "WAREHOUSE_SIZE_NOT_AVAILABLE",
    });
    expect(await user("user alter warehouse", `ALTER WAREHOUSE wh_${RUN} SET COMMENT = 'x'`)).toMatchObject({ status: 403, code: "INSUFFICIENT_PRIVILEGES" });
    expect(await admin("abort all queries", `ALTER WAREHOUSE wh_${RUN} ABORT ALL QUERIES`)).toMatchObject({ status: 200 });
    expect((await admin("alter warehouse unset", `ALTER WAREHOUSE wh_${RUN} UNSET AUTO_SUSPEND, COMMENT`)).status).toBe(200);
    expect((await admin("create warehouse to rename", `CREATE WAREHOUSE ww_${RUN} INITIALLY_SUSPENDED = TRUE`)).status).toBe(200);
    expect((await admin("rename warehouse", `ALTER WAREHOUSE ww_${RUN} RENAME TO wx_${RUN}`)).status).toBe(200);
    expect((await admin("show renamed warehouse", `SHOW WAREHOUSES LIKE 'WX_${RUN}'`)).rows).toHaveLength(1);
    expect((await admin("drop renamed warehouse", `DROP WAREHOUSE wx_${RUN}`)).status).toBe(200);

    // データベースとスキーマの属性・管理アクセス・改名（段階1Aの1A-02の3）。データベースの SET は MODIFY、ほかは OWNERSHIP。
    expect((await admin("alter database set", `ALTER DATABASE db_${RUN} SET COMMENT = 'contract' DATA_RETENTION_TIME_IN_DAYS = 2`)).status).toBe(200);
    expect(await admin("alter database bad retention", `ALTER DATABASE db_${RUN} SET DATA_RETENTION_TIME_IN_DAYS = -1`)).toMatchObject({
      code: "INVALID_PARAMETER_VALUE",
    });
    expect((await admin("alter database unset", `ALTER DATABASE db_${RUN} UNSET COMMENT, DATA_RETENTION_TIME_IN_DAYS`)).status).toBe(200);
    expect((await admin("enable managed access", `ALTER SCHEMA db_${RUN}.s ENABLE MANAGED ACCESS`)).status).toBe(200);
    expect(await user("user alter schema", `ALTER SCHEMA db_${RUN}.s DISABLE MANAGED ACCESS`)).toMatchObject({ status: 403, code: "INSUFFICIENT_PRIVILEGES" });
    expect((await admin("disable managed access", `ALTER SCHEMA db_${RUN}.s DISABLE MANAGED ACCESS`)).status).toBe(200);
    expect((await admin("create database to rename", `CREATE DATABASE dd_${RUN}`)).status).toBe(200);
    expect((await admin("create schema to rename", `CREATE SCHEMA dd_${RUN}.a`)).status).toBe(200);
    expect((await admin("rename database", `ALTER DATABASE dd_${RUN} RENAME TO de_${RUN}`)).status).toBe(200);
    expect((await admin("rename schema", `ALTER SCHEMA de_${RUN}.a RENAME TO de_${RUN}.b`)).status).toBe(200);
    expect((await admin("show renamed schema", `SHOW SCHEMAS LIKE 'B' IN DATABASE de_${RUN}`)).rows).toHaveLength(1);
    expect(await admin("move schema", `ALTER SCHEMA de_${RUN}.b RENAME TO db_${RUN}.b`)).toMatchObject({ status: 501, code: "FEATURE_NOT_SUPPORTED" });
    expect((await admin("drop renamed database", `DROP DATABASE de_${RUN}`)).status).toBe(200);

    // テーブルとビューのカタログだけの変更（段階1Aの1A-02の4a）。
    // 改名用のウェアハウスを作って落としたので、現在のウェアハウスを戻す（テーブルの作成はウェアハウスを使う）。
    expect((await admin("use warehouse again", `USE WAREHOUSE wh_${RUN}`)).status).toBe(200);
    expect((await admin("create table with column comment", `CREATE TABLE db_${RUN}.s.notes (id NUMBER COMMENT 'key', body VARCHAR)`)).status).toBe(200);
    // 1B-01: 保持期間は制御プレーンで決定し、UNSET 後はその時点の親の値を使う。
    const retention = "DATA_RETENTION_TIME_IN_DAYS";
    const notesTable = `db_${RUN}.s.notes`;
    const days = async (step: string) =>
      param(await admin(step, `SHOW PARAMETERS IN TABLE ${notesTable}`, true), retention);
    expect(await admin("table retention zero", `ALTER TABLE ${notesTable} SET ${retention} = 0`))
      .toMatchObject({ status: 200, route: "control" });
    expect((await admin("schema retention", `ALTER SCHEMA db_${RUN}.s SET ${retention} = 7`)).status).toBe(200);
    expect(await admin("invalid retention", `ALTER TABLE ${notesTable} SET ${retention} = 91`))
      .toMatchObject({ code: "INVALID_PARAMETER_VALUE" });
    expect(await days("table retention override")).toEqual(["0", "TABLE"]);
    expect(await admin("inherit retention", `ALTER TABLE ${notesTable} UNSET ${retention}`))
      .toMatchObject({ status: 200, route: "control" });
    expect(await days("inherited retention")).toEqual(["7", "SCHEMA"]);
    expect((await admin("reset schema retention", `ALTER SCHEMA db_${RUN}.s UNSET ${retention}`)).status).toBe(200);
    expect(await days("default retention")).toEqual(["1", ""]);
    for (const clause of [`SET ${retention} = 3`, `UNSET ${retention}`]) {
      for (const name of ["notes", "missing"]) {
        expect(await user(`hidden table ${name} ${clause}`, `ALTER TABLE db_${RUN}.s.${name} ${clause}`))
          .toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
      }
      expect(await user(`reader cannot change ${clause}`, `ALTER TABLE db_${RUN}.s.people ${clause}`))
        .toMatchObject({ status: 403, code: "INSUFFICIENT_PRIVILEGES" });
    }
    // 1B-01. Dynamic query IDs stay out of the cross-target transcript.
    const tt = `db_${RUN}.s.tt_versions`;
    expect((await admin("history create", `CREATE TABLE ${tt} (id BIGINT)`)).status).toBe(200);
    const append = async (id: number) => {
      const response = await post("/v1/sql", { sql: `INSERT INTO ${tt} VALUES (${id})` }, { authorization: `Bearer ${adminToken}` });
      const step = await normalize(`history write ${id}`, response);
      transcript.push(step);
      expect(step.rows).toEqual([[1]]);
      const query = response.headers.get("x-shirokuma-query-id");
      expect(query).toBeTruthy();
      return query;
    };
    const firstId = await append(1);
    const between = new Date().toISOString();
    await new Promise(resolve => setTimeout(resolve, 1200));
    const secondId = await append(2);
    const asOf = (step: string, clause: string) => admin(step, `SELECT id FROM ${tt} ${clause} ORDER BY id`);
    expect((await asOf("history offset past", "AT(OFFSET => -1)")).rows).toEqual([[1]]);
    expect((await asOf("history offset now", "AT(OFFSET => 0)")).rows).toEqual([[1], [2]]);
    expect((await asOf("history timestamp", `AT(TIMESTAMP => '${between}'::TIMESTAMP_LTZ)`)).rows).toEqual([[1]]);
    expect((await asOf("history before first", `BEFORE(STATEMENT => '${firstId}')`)).rows).toEqual([]);
    expect((await asOf("history at first", `AT(STATEMENT => '${firstId}')`)).rows).toEqual([[1]]);
    expect((await asOf("history before second", `BEFORE(STATEMENT => '${secondId}')`)).rows).toEqual([[1]]);
    expect((await asOf("history at second", `AT(STATEMENT => '${secondId}')`)).rows).toEqual([[1], [2]]);
    expect((await admin("history join versions", `SELECT a.id, b.id FROM ${tt} BEFORE(STATEMENT => '${secondId}') a JOIN ${tt} b ON a.id < b.id`)).rows).toEqual([[1,2]]);
    const unavailable = { status: 400, code: "TIME_TRAVEL_DATA_NOT_AVAILABLE" };
    expect(await admin("history wrong table", `SELECT * FROM ${notesTable} AT(STATEMENT => '${firstId}')`)).toMatchObject(unavailable);
    expect(await user("history hidden", `SELECT * FROM ${tt} AT(STATEMENT => '${firstId}')`)).toMatchObject({code:"OBJECT_NOT_FOUND"});
    expect(await asOf("history expired", "AT(OFFSET => -86401)")).toMatchObject(unavailable);
    expect(await asOf("history before creation", "AT(OFFSET => -3600)")).toMatchObject(unavailable);
    expect(await asOf("history future", "AT(TIMESTAMP => '2099-01-01')")).toMatchObject(unavailable);
    expect(await asOf("history bad timestamp", "AT(TIMESTAMP => 'bad')")).toMatchObject({code:"INVALID_PARAMETER_VALUE"});
    expect((await admin("history disable", `ALTER TABLE ${tt} SET DATA_RETENTION_TIME_IN_DAYS = 0`)).status).toBe(200);
    expect(await asOf("history disabled", `AT(STATEMENT => '${secondId}')`)).toMatchObject(unavailable);
    expect((await asOf("history current unaffected", "")).rows).toEqual([[1],[2]]);
    expect((await admin("history replace", `CREATE OR REPLACE TABLE ${tt} (id BIGINT)`)).status).toBe(200);
    expect(await asOf("history replaced", `AT(STATEMENT => '${secondId}')`)).toMatchObject(unavailable);
    expect((await admin("history drop", `DROP TABLE ${tt}`)).status).toBe(200);
    expect((await admin("column comment", `ALTER TABLE db_${RUN}.s.notes ALTER COLUMN body COMMENT 'text'`)).status).toBe(200);
    const notesDesc = await admin("describe commented table", `DESCRIBE TABLE db_${RUN}.s.notes`);
    expect(pick(notesDesc, "name", "comment")).toEqual([
      ["ID", "key"],
      ["BODY", "text"],
    ]);
    expect((await admin("create table like", `CREATE TABLE db_${RUN}.s.notes_like LIKE db_${RUN}.s.notes`)).status).toBe(200);
    expect((await admin("describe table like", `DESCRIBE TABLE db_${RUN}.s.notes_like`)).rows).toHaveLength(2);
    expect((await admin("rename table", `ALTER TABLE db_${RUN}.s.notes RENAME TO notes_renamed`)).status).toBe(200);
    expect((await admin("select renamed table", `SELECT COUNT(*) FROM db_${RUN}.s.notes_renamed`)).rows).toEqual([[0]]);
    expect((await admin("create view with column comment", `CREATE VIEW db_${RUN}.s.notes_v (nid COMMENT 'note id') AS SELECT id FROM db_${RUN}.s.notes_renamed`)).status).toBe(200);
    expect((await admin("set view secure", `ALTER VIEW db_${RUN}.s.notes_v SET SECURE`)).status).toBe(200);
    expect(await user("user alter view", `ALTER VIEW db_${RUN}.s.notes_v UNSET SECURE`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect((await admin("rename view", `ALTER VIEW db_${RUN}.s.notes_v RENAME TO notes_v2`)).status).toBe(200);
    expect((await admin("drop renamed view", `DROP VIEW db_${RUN}.s.notes_v2`)).status).toBe(200);
    expect((await admin("drop renamed table", `DROP TABLE db_${RUN}.s.notes_renamed`)).status).toBe(200);
    expect((await admin("drop table like", `DROP TABLE db_${RUN}.s.notes_like`)).status).toBe(200);

    // 列の構造の変更（段階1Aの1A-02の4b）: Icebergのメタデータにコミットしてから公開し、公開済みのschema IDで読む。
    const cols = `db_${RUN}.s.cols`;
    expect((await admin("create table for columns", `CREATE TABLE ${cols} (id INT NOT NULL, name VARCHAR(20), price NUMBER(10,2))`)).status).toBe(200);
    expect((await admin("insert before column changes", `INSERT INTO ${cols} (id, name, price) VALUES (1, 'a', 2)`)).rows).toEqual([[1]]);
    expect((await admin("add column", `ALTER TABLE ${cols} ADD COLUMN note VARCHAR COMMENT 'n'`)).status).toBe(200);
    expect((await admin("select added column", `SELECT id, note FROM ${cols}`)).rows).toEqual([[1, null]]);
    expect((await admin("insert into added column", `INSERT INTO ${cols} (id, name, price, note) VALUES (2, 'b', 3, 'x')`)).rows).toEqual([[1]]);
    expect((await admin("rename column", `ALTER TABLE ${cols} RENAME COLUMN name TO title`)).status).toBe(200);
    expect((await admin("select renamed column", `SELECT id, title FROM ${cols} ORDER BY id`)).rows).toEqual([
      [1, "a"],
      [2, "b"],
    ]);
    expect((await admin("widen column", `ALTER TABLE ${cols} ALTER COLUMN price SET DATA TYPE NUMBER(12,2)`)).status).toBe(200);
    expect(await admin("narrow column", `ALTER TABLE ${cols} ALTER COLUMN price SET DATA TYPE NUMBER(8,2)`)).toMatchObject({
      status: 400,
      code: "INVALID_PARAMETER_VALUE",
    });
    expect((await admin("drop not null", `ALTER TABLE ${cols} ALTER COLUMN id DROP NOT NULL`)).status).toBe(200);
    expect(await admin("reject existing null", `ALTER TABLE ${cols} ALTER COLUMN note SET NOT NULL`)).toMatchObject({ code: "POLICY_VIOLATION" });
    expect((await admin("set not null", `ALTER TABLE ${cols} ALTER COLUMN id SET NOT NULL`)).status).toBe(200);
    expect((await admin("repeat not null", `ALTER TABLE ${cols} ALTER COLUMN id SET NOT NULL`)).status).toBe(200);
    expect((await admin("drop column", `ALTER TABLE ${cols} DROP COLUMN note`)).status).toBe(200);
    // 数値の値は結果の形式で比べにくいので、件数で読めることを確かめる。
    expect((await admin("select after drop column", `SELECT COUNT(id), COUNT(title), COUNT(price) FROM ${cols}`)).rows).toEqual([[2, 2, 2]]);
    const colsDesc = await admin("describe changed table", `DESCRIBE TABLE ${cols}`);
    expect(colsDesc.rows?.map((r) => [r[0], r[1], r[3]])).toEqual([
      ["ID", "INT", "N"],
      ["TITLE", "VARCHAR(20)", "Y"],
      ["PRICE", "NUMBER(12,2)", "Y"],
    ]);
    expect(await user("user alter columns", `ALTER TABLE ${cols} ADD COLUMN x NUMBER`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    const columnId = uuid7();
    for (const id of [columnId, columnId.toUpperCase()]) {
      expect(await sqlWithOperation(adminToken, "column change with operation id", `ALTER TABLE ${cols} ADD COLUMN y NUMBER`, id))
        .toMatchObject({status: 200, operation: columnId});
    }
    expect((await admin("drop column table", `DROP TABLE ${cols}`)).status).toBe(200);

    // 手動のテーブル保守（段階2-09）: クラスタリングキーの設定・解除とコンパクションの小さな確認。
    const maint = `db_${RUN}.s.maint`;
    expect((await admin("create maintenance table", `CREATE TABLE ${maint} (id BIGINT NOT NULL, grp VARCHAR)`)).status).toBe(200);
    expect((await admin("insert maintenance table", `INSERT INTO ${maint} VALUES (2, 'b'), (1, 'a'), (3, 'a')`)).status).toBe(200);
    const badCluster = await admin("reject unknown clustering column", `ALTER TABLE ${maint} CLUSTER BY (missing)`);
    expect(badCluster.status).toBe(404);
    expect(badCluster.code).toBe("OBJECT_NOT_FOUND");
    expect((await admin("cluster maintenance table", `ALTER TABLE ${maint} CLUSTER BY (grp, id)`)).status).toBe(200);
    const keyDrop = await admin("reject clustered key column drop", `ALTER TABLE ${maint} DROP COLUMN id`);
    expect(keyDrop.status).toBe(501);
    expect(keyDrop.code).toBe("FEATURE_NOT_SUPPORTED");
    expect((await admin("compact maintenance table", `ALTER TABLE ${maint} COMPACT`)).status).toBe(200);
    expect((await admin("uncluster maintenance table", `ALTER TABLE ${maint} DROP CLUSTERING KEY`)).status).toBe(200);
    expect((await admin("drop unclustered key column", `ALTER TABLE ${maint} DROP COLUMN id`)).status).toBe(200);
    expect((await admin("read maintenance table", `SELECT grp FROM ${maint} ORDER BY grp`)).rows).toEqual([["a"], ["a"], ["b"]]);
    expect((await admin("drop maintenance table", `DROP TABLE ${maint}`)).status).toBe(200);

    // CREATE TABLE の列のマスキングポリシー: 公開と同時に割り当てる。
    expect((await admin("create table with masking", `CREATE TABLE db_${RUN}.s.masked (id INT, secret VARCHAR WITH MASKING POLICY db_${RUN}.s.hide)`)).status).toBe(200);
    expect((await admin("insert masked", `INSERT INTO db_${RUN}.s.masked VALUES (1, 's')`)).rows).toEqual([[1]]);
    expect((await admin("describe masked", `DESCRIBE TABLE db_${RUN}.s.masked`)).rows?.map((r) => r[10])).toEqual([null, `DB_${RUN.toUpperCase()}.S.HIDE`]);
    expect((await admin("drop masked", `DROP TABLE db_${RUN}.s.masked`)).status).toBe(200);

    // 権限とポリシーの残りの文（段階1Aの1A-02の5）。
    const s5 = `db_${RUN}.s`;
    expect((await admin("create role for revoke on all", `CREATE ROLE rv_${RUN}`)).status).toBe(200);
    expect((await admin("grant on all", `GRANT SELECT ON ALL TABLES IN SCHEMA ${s5} TO ROLE rv_${RUN}`)).status).toBe(200);
    expect((await admin("show grants after grant on all", `SHOW GRANTS TO ROLE rv_${RUN}`)).rows?.length).toBeGreaterThan(0);
    expect((await admin("revoke on all", `REVOKE SELECT ON ALL TABLES IN SCHEMA ${s5} FROM ROLE rv_${RUN}`)).status).toBe(200);
    expect((await admin("show grants after revoke on all", `SHOW GRANTS TO ROLE rv_${RUN}`)).rows).toEqual([]);
    expect((await admin("grant on future", `GRANT SELECT ON FUTURE TABLES IN SCHEMA ${s5} TO ROLE rv_${RUN}`)).status).toBe(200);
    const futureToRole = await admin("show future grants to role", `SHOW FUTURE GRANTS TO ROLE rv_${RUN}`);
    expect(futureToRole.rows?.map((r) => [r[1], r[2], r[3]])).toEqual([["SELECT", "TABLE", `DB_${RUN.toUpperCase()}.S.<TABLE>`]]);
    expect(await user("user show future grants to role", `SHOW FUTURE GRANTS TO ROLE rv_${RUN}`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect((await admin("drop role for revoke on all", `DROP ROLE rv_${RUN}`)).status).toBe(200);
    expect((await admin("comment policy", `ALTER MASKING POLICY ${s5}.hide SET COMMENT = 'masks email'`)).status).toBe(200);
    expect((await admin("show commented policy", `SHOW MASKING POLICIES LIKE 'HIDE' IN SCHEMA ${s5}`)).rows?.map((r) => r[6])).toEqual(["masks email"]);
    expect((await admin("unset policy comment", `ALTER MASKING POLICY ${s5}.hide UNSET COMMENT`)).status).toBe(200);
    expect((await admin("create policy to rename", `CREATE ROW ACCESS POLICY ${s5}.gate AS (v INT) RETURNS BOOLEAN -> TRUE`)).status).toBe(200);
    expect((await admin("rename policy", `ALTER ROW ACCESS POLICY ${s5}.gate RENAME TO gate2`)).status).toBe(200);
    expect((await admin("show renamed policy", `SHOW ROW ACCESS POLICIES LIKE 'GATE2' IN SCHEMA ${s5}`)).rows).toHaveLength(1);
    expect((await admin("drop renamed policy", `DROP ROW ACCESS POLICY ${s5}.gate2`)).status).toBe(200);
    const refs = await admin("show policy references", `SHOW POLICY REFERENCES FOR POLICY ${s5}.hide`);
    // 削除したテーブル（masked）の割り当ては保持期間中は残り、解除できる時期を返す（仕様書 §7.2）。
    expect(refs.rows?.map((r) => [r[1], r[3], r[5], r[7], r[8] !== null])).toEqual([
      ["MASKING POLICY", `DB_${RUN.toUpperCase()}.S.MASKED`, "SECRET", "ASSIGNED", true],
      ["MASKING POLICY", `DB_${RUN.toUpperCase()}.S.PEOPLE`, "EMAIL", "ASSIGNED", false],
    ]);
    expect(await user("user show policy references", `SHOW POLICY REFERENCES FOR POLICY ${s5}.hide`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect((await admin("show starts with and limit", `SHOW TABLES IN SCHEMA ${s5} STARTS WITH 'PEO' LIMIT 1`)).rows?.map((r) => r[1])).toEqual(["PEOPLE"]);
    expect(await admin("show limit out of range", `SHOW TABLES IN SCHEMA ${s5} LIMIT 0`)).toMatchObject({ status: 400, code: "INVALID_PARAMETER_VALUE" });

    // 操作ID（段階1Aの1A-01、仕様書 §3.6.7）: 制御プレーンの書き込みは操作として記録し、同じIDの再送は最初の結果を返す。
    // 同じIDで別の文は断る。SHOW OPERATIONS は本人の操作を返し、ほかの人には見えない。ウェアハウスの文の操作IDは1A-04。
    const op = uuid7();
    const concurrent = await Promise.all(Array.from({ length: 4 }, (_, i) =>
      sqlWithOperation(adminToken, "concurrent create role", `CREATE ROLE op_${RUN}`, i % 2 ? op.toUpperCase() : op)));
    for (const reply of concurrent) expect(reply).toMatchObject({ status: 200, operation: op });
    expect(await sqlWithOperation(adminToken, "resend the same operation", `CREATE ROLE op_${RUN}`, op)).toMatchObject({ status: 200, operation: op });
    expect(await sqlWithOperation(adminToken, "reuse the operation id", `CREATE ROLE op2_${RUN}`, op)).toMatchObject({ status: 409, code: "OPERATION_ID_CONFLICT" });
    const shown = await admin("show own operation", `SHOW OPERATIONS ID = '${op}'`);
    expect(shown.status).toBe(200);
    expect(shown.rows?.map((r) => [r[0], r[1], r[2], r[5]])).toEqual([[op, "CREATE ROLE", "COMMITTED", "NONE"]]);
    expect(await user("show another user's operation", `SHOW OPERATIONS ID = '${op}'`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect(await sqlWithOperation(userToken, "warehouse statement with operation id", "SELECT 1", uuid7())).toMatchObject({ status: 501, code: "FEATURE_NOT_SUPPORTED" });

    expect(await admin("set datetime and binary formats", "ALTER SESSION SET TIMEZONE = 'Asia/Tokyo' DATE_INPUT_FORMAT = 'DD/MM/YYYY' DATE_OUTPUT_FORMAT = 'YYYY.MM.DD' TIMESTAMP_INPUT_FORMAT = 'DD/MM/YYYY HH24:MI:SS TZHTZM' TIMESTAMP_OUTPUT_FORMAT = 'YYYY-MM-DD HH24:MI TZHTZM' BINARY_INPUT_FORMAT = 'BASE64' BINARY_OUTPUT_FORMAT = 'HEX'")).toMatchObject({status: 200});
    const formats = `db_${RUN}.s.formats`;
    expect(await admin("create format fixture", `CREATE TABLE ${formats} (d DATE, z TIMESTAMP_TZ, l TIMESTAMP_LTZ, b BINARY)`)).toMatchObject({status: 200});
    const input = "'09/12/2026 03:04:05 +0900'";
    expect(await admin("insert formatted inputs", `INSERT INTO ${formats} VALUES (TO_DATE('09/12/2026'), TO_TIMESTAMP_TZ(${input}), TO_TIMESTAMP_LTZ(${input}), TO_BINARY('yv4='))`)).toMatchObject({status: 200});
    expect(await admin("render formatted outputs", `SELECT TO_CHAR(d), TO_CHAR(z), TO_CHAR(l), TO_CHAR(b) FROM ${formats}`)).toMatchObject({rows: [["2026.12.09", "2026-12-09 03:04 +0900", "2026-12-09 03:04 +0900", "CAFE"]]});
    const fractions = ["1", "012", "123456"].map(f => `TO_CHAR(TO_TIMESTAMP_NTZ('2026-12-09 03:04:05.${f}', 'YYYY-MM-DD HH24:MI:SS.FF'), 'FF6')`);
    expect(await admin("scale variable fractional seconds", `SELECT ${fractions.join(", ")}`)).toMatchObject({rows: [["100000","012000","123456"]]});
    const wallClock = "YYYY-MM-DD HH24:MI:SS";
    expect(await admin("preserve NTZ wall clock", `SELECT TO_CHAR(TO_TIMESTAMP_NTZ(${input}), '${wallClock}'), TO_CHAR(TO_TIMESTAMP_NTZ('2026-12-09T03:04:05+09:00', 'AUTO'), '${wallClock}'), TO_CHAR(TO_TIMESTAMP_NTZ('2026-12-09 03:04:05 +0900', 'AUTO'), '${wallClock}')`)).toMatchObject({rows: [Array(3).fill("2026-12-09 03:04:05")]});
    expect(await admin("render numeric epoch", "SELECT TO_CHAR(TO_TIMESTAMP(0), 'YYYY-MM-DD HH24:MI:SS'), TO_CHAR(TO_TIMESTAMP(-1.5), 'SS.FF3'), TO_CHAR(TO_DATE(1), 'YYYY-MM-DD'), TO_CHAR(TO_TIMESTAMP_LTZ(0))")).toMatchObject({rows: [["1970-01-01 00:00:00","58.500","1970-01-02","1970-01-01 09:00 +0900"]]});
    expect(await admin("convert typed date at local midnight", `SELECT TO_CHAR(TO_TIMESTAMP_NTZ(d), '${wallClock}'), TO_CHAR(TO_TIMESTAMP_LTZ(d)), TO_CHAR(TO_TIMESTAMP_TZ(d)) FROM ${formats}`)).toMatchObject({rows: [["2026-12-09 00:00:00","2026-12-09 00:00 +0900","2026-12-08 15:00 +0000"]]});
    expect(await admin("convert typed LTZ TZ and NTZ", `SELECT TO_CHAR(TO_TIMESTAMP_NTZ(l), '${wallClock}'), TO_CHAR(TO_TIMESTAMP_NTZ(z), '${wallClock}'), TO_CHAR(TO_TIMESTAMP_TZ(TO_TIMESTAMP_NTZ(l))), TO_CHAR(TO_TIMESTAMP_LTZ(z)), TO_CHAR(TO_TIMESTAMP_NTZ(TO_TIMESTAMP_LTZ('2026-12-09 03:04:05', 'AUTO')), '${wallClock}') FROM ${formats}`)).toMatchObject({rows: [["2026-12-09 03:04:05","2026-12-09 03:04:05","2026-12-08 18:04 +0000","2026-12-09 03:04 +0900","2026-12-09 03:04:05"]]});
    expect(await admin("update with local timestamp predicate", `UPDATE ${formats} SET b = TO_BINARY('AA==') WHERE TO_CHAR(l) = '2026-12-09 03:04 +0900'`)).toMatchObject({rows: [[1]]});
    expect(await admin("delete with local timestamp predicate", `DELETE FROM ${formats} WHERE TO_CHAR(l) = '2026-12-09 03:04 +0900' AND TO_CHAR(b) = '00'`)).toMatchObject({rows: [[1]]});
    expect(await admin("drop format fixture", `DROP TABLE ${formats}`)).toMatchObject({status: 200});
    expect(await admin("reset output formatting", "ALTER SESSION UNSET TIMEZONE, DATE_INPUT_FORMAT, DATE_OUTPUT_FORMAT, TIMESTAMP_INPUT_FORMAT, TIMESTAMP_OUTPUT_FORMAT, BINARY_INPUT_FORMAT, BINARY_OUTPUT_FORMAT")).toMatchObject({status: 200});
    const explainSql = "SELECT 1 AS n";
    const planText = await user("explain using text", `EXPLAIN USING TEXT ${explainSql}`);
    const planJson = await user("explain using json", `EXPLAIN USING JSON ${explainSql}`);
    expect(planText.status).toBe(200);
    expect(planJson.status).toBe(200);
    expect(JSON.parse(String(planJson.rows![0]![0])).plan).toEqual(planText.rows!.map(row => row[0]));

    const paged = async (sql: string, size: number, token = userToken) =>
      post("/v1/sql", { sql, page_size: size }, { authorization: `Bearer ${token}` });
    const getPage = (link: string, token = userToken) =>
      fetch(new URL(link, BASE), { headers: base({ authorization: `Bearer ${token}` }) });
    // 1B-01 §7.1・§4.3.13。同じ過去のデータに対し、現在の認可条件だけを変更する。
    {
      const fact = `${s5}.tt_secure`, map = `${s5}.tt_permit`, rap = `${s5}.tt_region`;
      const role = `R_${RUN}`;
      const change = async (label: string, sql: string) => {
        expect(await admin(`history ${label}`, sql), label).toMatchObject({ status: 200 });
      };
      const write = async (label: string, sql: string) => {
        const response = await post("/v1/sql", { sql }, { authorization: `Bearer ${adminToken}` });
        const step = await normalize(`history ${label}`, response);
        transcript.push(step);
        expect(step, label).toMatchObject({ status: 200 });
        const id = response.headers.get("x-shirokuma-query-id");
        expect(id).toBeTruthy();
        return id;
      };
      await change("create protected table", `CREATE TABLE ${fact} (id BIGINT, region VARCHAR, secret VARCHAR)`);
      await change("create mapping", `CREATE TABLE ${map} (role_name VARCHAR, region VARCHAR)`);
      const oldMap = await write("seed mapping", `INSERT INTO ${map} VALUES ('${role}', 'west'), ('ACCOUNTADMIN', 'east'), ('ACCOUNTADMIN', 'west')`);
      const original = await write("seed protected table", `INSERT INTO ${fact} VALUES (1,'east','raw-A'), (2,'east','raw-B'), (3,'west','raw-C')`);
      const later = await write("change protected table", `UPDATE ${fact} SET secret = 'new'`);
      const at = `${fact} AT(STATEMENT => '${original}')`;
      const before = `${fact} BEFORE(STATEMENT => '${later}')`;
      const select = (from: string) => `SELECT id, secret FROM ${from} ORDER BY id`;
      const hidden = {status: 404, code: "OBJECT_NOT_FOUND"};
      const raw = [[1, "raw-A"], [2, "raw-B"], [3, "raw-C"]];
      expect(await user("history no current grant", select(at))).toMatchObject(hidden);
      await change("grant", `GRANT SELECT ON TABLE ${fact} TO ROLE ${role}`);
      expect((await user("history grant after commit", select(at))).rows).toEqual(raw);
      const unprotected = await paged(select(at), 1);
      const oldLink = unprotected.headers.get("x-shirokuma-next-page")!;
      expect(oldLink).toBeTruthy();
      await unprotected.arrayBuffer();
      await change("create row filter", `CREATE ROW ACCESS POLICY ${rap} AS (r VARCHAR) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM ${map} m WHERE m.role_name = CURRENT_ROLE() AND m.region = r)`);
      await change("apply row filter", `ALTER TABLE ${fact} ADD ROW ACCESS POLICY ${rap} ON (region)`);
      await change("apply mask", `ALTER TABLE ${fact} MODIFY COLUMN secret SET MASKING POLICY ${s5}.hide`);
      expect((await getPage(oldLink)).status).toBe(404);
      expect(await user("history mapping private", `SELECT * FROM ${map}`)).toMatchObject(hidden);
      expect((await user("history west", select(at))).rows).toEqual([[3, "***"]]);
      await change("switch mapping", `UPDATE ${map} SET region = 'east' WHERE role_name = '${role}'`);
      const east = [[1, "***"], [2, "***"]];
      expect((await user("history east", select(at))).rows).toEqual(east);
      expect((await user("history east before", select(before))).rows).toEqual(east);
      expect((await user("history masked predicate", `SELECT id FROM ${at} WHERE secret = 'raw-A'`)).rows).toEqual([]);
      expect((await admin("history admin", select(at))).rows).toEqual(raw);
      expect((await admin("history admin live", select(fact))).rows).toEqual([[1, "new"], [2, "new"], [3, "new"]]);
      // SQLから同じ表の過去版を直接読んでも、ポリシーは現行版を使う。
      await change("grant mapping", `GRANT SELECT ON TABLE ${map} TO ROLE ${role}`);
      expect((await user("history dual mapping", `SELECT f.id, f.secret, h.region FROM ${at} f CROSS JOIN ${map} AT(STATEMENT => '${oldMap}') h WHERE h.role_name = CURRENT_ROLE() ORDER BY f.id`)).rows)
        .toEqual([[1, "***", "west"], [2, "***", "west"]]);
      await change("revoke mapping", `REVOKE SELECT ON TABLE ${map} FROM ROLE ${role}`);
      // マッピング表自身のポリシーも元の利用者の文脈で評価する。
      await change("create nested filter", `CREATE ROW ACCESS POLICY ${s5}.tt_nested AS (r VARCHAR) RETURNS BOOLEAN -> CURRENT_ROLE() = 'ACCOUNTADMIN' AND r = 'east'`);
      await change("apply nested filter", `ALTER TABLE ${map} ADD ROW ACCESS POLICY ${s5}.tt_nested ON (region)`);
      expect((await user("history nested invoker", select(at))).rows).toEqual([]);
      expect((await admin("history nested admin", select(at))).rows).toEqual(raw.slice(0, 2));
      await change("detach nested filter", `ALTER TABLE ${map} DROP ROW ACCESS POLICY ${s5}.tt_nested`);
      await change("drop nested filter", `DROP ROW ACCESS POLICY ${s5}.tt_nested`);
      const protectedPage = await paged(select(at), 1);
      expect(protectedPage.headers.get("x-shirokuma-internal-mapping-pins")).toBeNull();
      const link = protectedPage.headers.get("x-shirokuma-next-page")!;
      expect(link).toBeTruthy();
      expect((await normalize("history page one", protectedPage)).rows).toEqual([east[0]]);
      expect((await normalize("history page two", await getPage(link))).rows).toEqual([east[1]]);
      await change("reset mapping", `UPDATE ${map} SET region = 'west' WHERE role_name = '${role}'`);
      expect((await getPage(link)).status).toBe(404);
      expect((await user("history west again", select(before))).rows).toEqual([[3, "***"]]);
      await change("revoke", `REVOKE SELECT ON TABLE ${fact} FROM ROLE ${role}`);
      expect(await user("history revoked", select(at))).toMatchObject(hidden);
      await change("restore", `GRANT SELECT ON TABLE ${fact} TO ROLE ${role}`);
      await change("unset mask", `ALTER TABLE ${fact} MODIFY COLUMN secret UNSET MASKING POLICY`);
      expect((await user("history mask removed", select(at))).rows).toEqual([[3, "raw-C"]]);
      await change("rename", `ALTER TABLE ${fact} RENAME COLUMN secret TO renamed`);
      await change("mask renamed", `ALTER TABLE ${fact} MODIFY COLUMN renamed SET MASKING POLICY ${s5}.hide`);
      expect((await user("history renamed field", `SELECT id, renamed FROM ${at} ORDER BY id`)).rows).toEqual([[3, "***"]]);
      await change("unset renamed", `ALTER TABLE ${fact} MODIFY COLUMN renamed UNSET MASKING POLICY`);
      await change("reuse name", `ALTER TABLE ${fact} ADD COLUMN secret VARCHAR`);
      await change("mask reused", `ALTER TABLE ${fact} MODIFY COLUMN secret SET MASKING POLICY ${s5}.hide`);
      expect(await user("history different field", `SELECT id FROM ${at}`)).toMatchObject({status: 422, code: "POLICY_VIOLATION"});
      await change("detach reused mask", `ALTER TABLE ${fact} MODIFY COLUMN secret UNSET MASKING POLICY`);
      // マスク対象自体は過去にもある。追加の引数だけがない場合も拒否する。
      await change("create conditional mask", `CREATE MASKING POLICY ${s5}.tt_cond AS (v VARCHAR, flag VARCHAR) RETURNS VARCHAR -> CASE WHEN flag = 'ok' THEN v ELSE '***' END`);
      await change("apply conditional mask", `ALTER TABLE ${fact} MODIFY COLUMN renamed SET MASKING POLICY ${s5}.tt_cond USING (renamed, secret)`);
      expect(await user("history missing mask argument", select(before))).toMatchObject({status: 422, code: "POLICY_VIOLATION"});
      await change("detach conditional mask", `ALTER TABLE ${fact} MODIFY COLUMN renamed UNSET MASKING POLICY`);
      await change("drop conditional mask", `DROP MASKING POLICY ${s5}.tt_cond`);
      await change("detach row filter", `ALTER TABLE ${fact} DROP ROW ACCESS POLICY ${rap}`);
      await change("drop protected table", `DROP TABLE ${fact}`);
      await change("drop row filter", `DROP ROW ACCESS POLICY ${rap}`);
      await change("drop mapping", `DROP TABLE ${map}`);
    }
    const ordered = `SELECT id FROM db_${RUN}.s.people ORDER BY id`;
    const readIds = async (res: Response) => {
      if (!res.ok) throw new Error(await res.text());
      const t = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
      return Array.from(t.getChildAt(0)!, Number);
    };
    // 100万行。実際のHTTPの次ページリンクをたどり、各行を順に照合する。
    const digitTable = `${s5}.digits`;
    expect(await admin("create page fixture", `CREATE TABLE ${digitTable} (d INT)`)).toMatchObject({ status: 200 });
    const values = Array.from({length: 1000}, (_, i) => `(${i})`).join(",");
    expect(await admin("seed page fixture", `INSERT INTO ${digitTable} VALUES ${values}`)).toMatchObject({ status: 200 });
    const pairs = `${digitTable} AS a CROSS JOIN ${digitTable} AS b`;
    let page = await paged(`SELECT a.d * 1000 + b.d AS n FROM ${pairs} ORDER BY n`, 32768, adminToken);
    const resultLink = page.headers.get("x-shirokuma-next-page")!;
    let seen = 0;
    for (;;) {
      const ids = await readIds(page);
      expect(ids.length).toBe(Math.min(32768, 1_000_000 - seen));
      for (const id of ids) if (id !== seen++) throw new Error("out of order page");
      const next = page.headers.get("x-shirokuma-next-page");
      if (!next) break;
      page = await getPage(next, adminToken);
    }
    expect(seen).toBe(1_000_000);
    const smallQuery = `SELECT d FROM ${digitTable} ORDER BY d`;
    expect((await admin("set paged result cap", "ALTER SESSION SET ROWS_PER_RESULTSET = 3")).status).toBe(200);
    const capped = await paged(smallQuery, 2, adminToken);
    expect(await readIds(capped)).toEqual([0, 1]);
    const last = await getPage(capped.headers.get("x-shirokuma-next-page")!, adminToken);
    expect(await readIds(last)).toEqual([2]);
    expect(last.headers.get("x-shirokuma-next-page")).toBeNull();
    expect((await admin("unset paged result cap", "ALTER SESSION UNSET ROWS_PER_RESULTSET")).status).toBe(200);

    const deadline = Date.now() + 6500;
    const literal = new Date(deadline).toISOString();
    expect(await admin("create timed page policy", `CREATE ROW ACCESS POLICY ${s5}.timed AS (v INT) RETURNS BOOLEAN -> CURRENT_TIMESTAMP() < CAST('${literal}' AS TIMESTAMP)`)).toMatchObject({status: 200});
    expect(await admin("attach timed page policy", `ALTER TABLE ${digitTable} ADD ROW ACCESS POLICY ${s5}.timed ON (d)`)).toMatchObject({status: 200});
    const protectedQuery = `SELECT a.d FROM ${pairs} WHERE b.d < 10`;
    const protectedStream = await paged(protectedQuery, 1, adminToken);
    if (!protectedStream.ok) throw new Error(await protectedStream.text());
    expect(protectedStream.headers.get("x-shirokuma-first-page")).toBeNull();
    expect(protectedStream.headers.get("x-shirokuma-next-page")).toBeNull();
    const batches = tableFromIPC(new Uint8Array(await protectedStream.arrayBuffer()));
    expect(batches.numRows).toBe(10000);
    expect(batches.batches.length).toBeGreaterThan(1);
    const protectedPage = (r: Response) => resultLink.replace(/[^/]+\/pages\/1$/, `${r.headers.get("x-shirokuma-query-id")}/pages/0`);
    const interrupted = await paged(protectedQuery, 1, adminToken);
    const reader = interrupted.body!.getReader();
    expect((await reader.read()).done).toBe(false);
    await reader.cancel();
    expect((await getPage(protectedPage(interrupted), adminToken)).status).toBe(404);
    await new Promise(resolve => setTimeout(resolve, Math.max(0, deadline - Date.now() + 50)));
    expect((await getPage(protectedPage(protectedStream), adminToken)).status).toBe(404);
    expect(await readIds(await paged(smallQuery, 1, adminToken))).toEqual([]);
    expect((await admin("drop page digits", `DROP TABLE ${s5}.digits`)).status).toBe(200);
    // CSV は結果が1ページだけでも先頭から再認可する。
    const single = await paged(ordered, 10);
    expect(await readIds(single)).toEqual([1, 2]);
    expect(single.headers.get("x-shirokuma-next-page")).toBeNull();
    const start = single.headers.get("x-shirokuma-first-page")!;
    expect(start.endsWith(`/${single.headers.get("x-shirokuma-query-id")}/pages/0`)).toBe(true);
    expect(await readIds(await getPage(start))).toEqual([1, 2]);
    expect((await getPage(start, adminToken)).status).toBe(404);
    const first = await paged(ordered, 1);
    expect(await readIds(first)).toEqual([1]);
    const next = first.headers.get("x-shirokuma-next-page")!;
    expect(first.headers.get("x-shirokuma-first-page")).toBe(next.replace(/1$/, "0"));
    expect(await readIds(await getPage(next))).toEqual([2]);
    expect((await getPage(next, adminToken)).status).toBe(404);
    const plain = await post("/v1/sql", { sql: ordered }, { authorization: `Bearer ${userToken}` });
    expect(plain.headers.get("x-shirokuma-first-page")).toBeNull();
    expect(await readIds(plain)).toEqual([1, 2]);
    expect((await getPage(next.replace(first.headers.get("x-shirokuma-query-id")!, plain.headers.get("x-shirokuma-query-id")!))).status).toBe(404);
    // REVOKE → 拒否（REVOKE が成功を返した後の文は、エンジンに届く前に拒否される）。
    expect((await admin("revoke", `REVOKE SELECT ON TABLE db_${RUN}.s.people FROM ROLE r_${RUN}`)).status).toBe(200);
    expect(await (await getPage(next)).json()).toMatchObject({ code: "OBJECT_NOT_FOUND" });
    expect(await (await getPage(start)).json()).toMatchObject({ code: "OBJECT_NOT_FOUND" });
    const denied = await user("user select after revoke", `SELECT id, email FROM db_${RUN}.s.people ORDER BY id`);
    expect(denied).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect((await admin("revoke warehouse", `REVOKE USAGE ON WAREHOUSE wh_${RUN} FROM ROLE r_${RUN}`)).status).toBe(200);
    expect(await user("user select without warehouse", "SELECT 1")).toMatchObject({ status: 400, code: "NO_CURRENT_WAREHOUSE" });

    // 使えなくなった既定値（USAGE を取り消したウェアハウス）は空にして、ログインは成功させる（仕様書 §5.1）。
    const withoutWarehouse = await openSession(cookie);
    expect(withoutWarehouse.status).toBe(201);
    expect(withoutWarehouse.session).toMatchObject({ role: `R_${RUN}`, warehouse: null, database: `DB_${RUN}`, schema: "S" });

  });

  // 仕様書 §4.3 の判定の規則（段階1Aの1A-02の6）。規則ごとに、規則が効く場面と効かない場面を両ターゲットで確かめる。
  // CLONE（§4.3の8・14）の専用試験は apps/edge/test/clone-contract.mjs。Time Travel（13）は上の照会試験で確認する。
  it("仕様書 §4.3 の判定の規則", { timeout: TIMEOUT }, async () => {
    const open = async (user: string) => {
      const res = await post("/v1/sessions", { user });
      expect(res.status, user).toBe(201);
      return sqlAs(((await res.json()) as { token: string }).token);
    };
    type As = ReturnType<typeof sqlAs>;
    const label = (sql: string) => `§4.3 ${sql.replaceAll(RUN, "<run>").replaceAll(RUN.toLowerCase(), "<run>")}`;
    /** どれも成功する文。 */
    const ok = async (as: As, script: string[]) => {
      for (const q of script) expect((await as(label(q), q)).status, q).toBe(200);
    };
    const fails = async (as: As, q: string, code: string) => expect(await as(label(q), q), q).toMatchObject({ code });
    const rows = async (as: As, q: string) => {
      const r = await as(label(q), q);
      expect(r.status, q).toBe(200);
      return r;
    };
    const X = RUN;
    const db = `qd_${X}`;
    const ext = (subject: string) => `EXTERNAL_ID = (ISSUER = 'https://contract.example.test' SUBJECT = '${subject}-${X.toLowerCase()}')`;

    const admin = await open("ADMIN");
    await ok(admin, [
      "USE ROLE ACCOUNTADMIN",
      "USE SECONDARY ROLES NONE",
      `CREATE WAREHOUSE qw_${X}`,
      `USE WAREHOUSE qw_${X}`,
      `CREATE DATABASE ${db}`,
      `CREATE SCHEMA ${db}.s`,
      `USE SCHEMA ${db}.s`,
      "CREATE TABLE t (id INT, region VARCHAR)",
      "INSERT INTO t VALUES (1, 'east'), (2, 'west')",
      `CREATE ROLE qa_${X}`,
      `CREATE ROLE qb_${X}`,
      `CREATE ROLE qc_${X}`,
      `CREATE USER qa_u_${X} ${ext("qa")} DEFAULT_ROLE = qa_${X} DEFAULT_SECONDARY_ROLES = ()`,
      `CREATE USER qb_u_${X} ${ext("qb")} DEFAULT_ROLE = qb_${X} DEFAULT_SECONDARY_ROLES = ()`,
      `GRANT ROLE qa_${X} TO USER qa_u_${X}`,
      `GRANT ROLE qb_${X} TO USER qb_u_${X}`,
      `GRANT USAGE ON WAREHOUSE qw_${X} TO ROLE qa_${X}`,
      `GRANT USAGE ON WAREHOUSE qw_${X} TO ROLE qb_${X}`,
    ]);
    const alice = await open(`QA_U_${X}`);
    const bob = await open(`QB_U_${X}`);
    await ok(alice, [`USE WAREHOUSE qw_${X}`]);
    await ok(bob, [`USE WAREHOUSE qw_${X}`]);
    const count = `SELECT COUNT(*) FROM ${db}.s.t`;

    // 1. アクセスの前提: データベースとスキーマの USAGE がなければ、テーブルの権限があっても見えない。
    await ok(admin, [`GRANT SELECT ON TABLE t TO ROLE qa_${X}`]);
    await fails(alice, count, "OBJECT_NOT_FOUND");
    await ok(admin, [`GRANT USAGE ON DATABASE ${db} TO ROLE qa_${X}`]);
    await fails(alice, count, "OBJECT_NOT_FOUND");
    await ok(admin, [`GRANT USAGE ON SCHEMA ${db}.s TO ROLE qa_${X}`]);
    expect((await rows(alice, count)).rows).toEqual([[2]]);

    // 2. 継承: 付与されたロールの権限を使える。循環する付与はエラー。
    await ok(admin, [
      `GRANT USAGE ON DATABASE ${db} TO ROLE qb_${X}`,
      `GRANT USAGE ON SCHEMA ${db}.s TO ROLE qb_${X}`,
      `GRANT SELECT ON TABLE t TO ROLE qc_${X}`,
      `GRANT ROLE qc_${X} TO ROLE qb_${X}`,
    ]);
    expect((await rows(bob, count)).rows).toEqual([[2]]);
    await fails(admin, `GRANT ROLE qb_${X} TO ROLE qc_${X}`, "ROLE_GRANT_CYCLE");
    await ok(admin, [`REVOKE ROLE qc_${X} FROM ROLE qb_${X}`, `REVOKE SELECT ON TABLE t FROM ROLE qc_${X}`]);
    await fails(bob, count, "OBJECT_NOT_FOUND");

    // 3. 所有権: 所有ロールはすべての権限を持ち、付与できる。
    await ok(admin, ["CREATE TABLE t2 (id INT)", `GRANT OWNERSHIP ON TABLE t2 TO ROLE qa_${X}`]);
    expect((await rows(alice, `SELECT COUNT(*) FROM ${db}.s.t2`)).rows).toEqual([[0]]);
    await ok(alice, [`GRANT SELECT ON TABLE ${db}.s.t2 TO ROLE qb_${X}`]);

    // 4. 権限の付与: WITH GRANT OPTION がなければ再付与できない。
    await fails(bob, `GRANT SELECT ON TABLE ${db}.s.t2 TO ROLE qc_${X}`, "INSUFFICIENT_PRIVILEGES");
    await ok(alice, [`GRANT SELECT ON TABLE ${db}.s.t2 TO ROLE qb_${X} WITH GRANT OPTION`]);
    await ok(bob, [`GRANT SELECT ON TABLE ${db}.s.t2 TO ROLE qc_${X}`]);

    // 5. 管理アクセススキーマ: オブジェクトの所有者でも付与できず、スキーマの所有者と MANAGE GRANTS だけが付与できる。
    await ok(admin, [`ALTER SCHEMA ${db}.s ENABLE MANAGED ACCESS`]);
    await fails(alice, `GRANT INSERT ON TABLE ${db}.s.t2 TO ROLE qc_${X}`, "INSUFFICIENT_PRIVILEGES");
    await ok(admin, [`GRANT INSERT ON TABLE t2 TO ROLE qc_${X}`, `REVOKE INSERT ON TABLE t2 FROM ROLE qc_${X}`]);
    await ok(admin, [`ALTER SCHEMA ${db}.s DISABLE MANAGED ACCESS`]);

    // 6. 取り消し: 付与者でないロールは取り消せない。再付与分があれば RESTRICT はエラー、CASCADE は再付与分も取り消す。
    await fails(bob, `REVOKE SELECT ON TABLE ${db}.s.t2 FROM ROLE qb_${X}`, "INSUFFICIENT_PRIVILEGES");
    await fails(alice, `REVOKE SELECT ON TABLE ${db}.s.t2 FROM ROLE qb_${X}`, "DEPENDENT_GRANTS_EXIST");
    await fails(alice, `REVOKE GRANT OPTION FOR SELECT ON TABLE ${db}.s.t2 FROM ROLE qb_${X}`, "DEPENDENT_GRANTS_EXIST");
    await ok(alice, [`REVOKE SELECT ON TABLE ${db}.s.t2 FROM ROLE qb_${X} CASCADE`]);
    const t2Grants = async () =>
      pick(await rows(admin, `SHOW GRANTS ON TABLE t2`), "privilege", "grantee_name", "granted_by")?.sort((a, b) =>
        JSON.stringify(a).localeCompare(JSON.stringify(b)),
      );
    // 所有権の行は付与者を持たない（granted_by は空）。
    expect(await t2Grants()).toEqual([["OWNERSHIP", `QA_${X}`, ""]]);

    // 7. 所有権の移転: 既存の付与があれば COPY か REVOKE CURRENT GRANTS が要る。COPY では付与者を新しい所有ロールに
    // 付け替え、新しい所有ロールは旧所有者の付与も取り消せる（6）。
    await ok(alice, [`GRANT SELECT ON TABLE ${db}.s.t2 TO ROLE qc_${X}`]);
    await fails(alice, `GRANT OWNERSHIP ON TABLE ${db}.s.t2 TO ROLE qb_${X}`, "CURRENT_GRANTS_EXIST");
    await ok(alice, [`GRANT OWNERSHIP ON TABLE ${db}.s.t2 TO ROLE qb_${X} COPY CURRENT GRANTS`]);
    expect(await t2Grants()).toEqual([
      ["OWNERSHIP", `QB_${X}`, ""],
      ["SELECT", `QC_${X}`, `QB_${X}`],
    ]);
    await ok(bob, [`REVOKE SELECT ON TABLE ${db}.s.t2 FROM ROLE qc_${X}`]);

    // 8. 将来の付与: 同じ種類にスキーマとデータベースの両方があれば、スキーマの指定だけを当てる。既存のものには及ばない。
    await ok(admin, [
      `GRANT SELECT ON FUTURE TABLES IN DATABASE ${db} TO ROLE qc_${X}`,
      `GRANT INSERT ON FUTURE TABLES IN SCHEMA ${db}.s TO ROLE qc_${X}`,
      "CREATE TABLE t3 (id INT)",
    ]);
    const toQc = async (table: string) =>
      pick(await rows(admin, `SHOW GRANTS ON TABLE ${table}`), "privilege", "grantee_name")?.filter((r) => r[1] === `QC_${X}`);
    expect(await toQc("t3")).toEqual([["INSERT", `QC_${X}`]]);
    expect(await toQc("t")).toEqual([]);
    await ok(admin, [
      `REVOKE SELECT ON FUTURE TABLES IN DATABASE ${db} FROM ROLE qc_${X}`,
      `REVOKE INSERT ON FUTURE TABLES IN SCHEMA ${db}.s FROM ROLE qc_${X}`,
    ]);

    // 9. セカンダリロール: 作成は主ロールだけで判定し、ほかの文は有効なロールの集合で判定する。GRANT の付与者は、
    // 根拠になったロール（主ロールが根拠にならなければセカンダリロール）。
    await ok(admin, [
      `GRANT ROLE qc_${X} TO USER qb_u_${X}`,
      `GRANT SELECT ON TABLE t TO ROLE qc_${X} WITH GRANT OPTION`,
      `GRANT CREATE TABLE ON SCHEMA ${db}.s TO ROLE qc_${X}`,
    ]);
    await fails(bob, count, "OBJECT_NOT_FOUND");
    await ok(bob, ["USE SECONDARY ROLES ALL"]);
    expect((await rows(bob, count)).rows).toEqual([[2]]);
    await fails(bob, `CREATE TABLE ${db}.s.bt (id INT)`, "INSUFFICIENT_PRIVILEGES");
    await ok(bob, [`GRANT SELECT ON TABLE ${db}.s.t TO ROLE qa_${X}`]);
    const tGrants = pick(await rows(admin, "SHOW GRANTS ON TABLE t"), "privilege", "grantee_name", "granted_by");
    expect(tGrants?.filter((r) => r[1] === `QA_${X}`).map((r) => r[2]).sort()).toEqual(["ACCOUNTADMIN", `QC_${X}`]);
    await ok(bob, ["USE SECONDARY ROLES NONE"]);

    // 10. ロールの削除: 所有していたオブジェクトは実行者の主ロールに移り、付与者だった付与は付与者を付け替えて残す。
    await ok(admin, [
      `CREATE ROLE qo_${X}`,
      `GRANT ROLE qo_${X} TO USER qa_u_${X}`,
      `GRANT USAGE ON DATABASE ${db} TO ROLE qo_${X}`,
      `GRANT USAGE ON SCHEMA ${db}.s TO ROLE qo_${X}`,
      "CREATE TABLE t4 (id INT)",
      `GRANT OWNERSHIP ON TABLE t4 TO ROLE qo_${X}`,
    ]);
    await ok(alice, [`USE ROLE qo_${X}`, `GRANT SELECT ON TABLE ${db}.s.t4 TO ROLE qa_${X}`, `USE ROLE qa_${X}`]);
    await ok(admin, [`DROP ROLE qo_${X}`]);
    expect(pick(await rows(admin, "SHOW GRANTS ON TABLE t4"), "privilege", "grantee_name", "granted_by")).toEqual([
      ["OWNERSHIP", "ACCOUNTADMIN", ""],
      ["SELECT", `QA_${X}`, "ACCOUNTADMIN"],
    ]);
    expect(pick(await rows(admin, `SHOW GRANTS TO USER qa_u_${X}`), "role")).toEqual([[`QA_${X}`]]);

    // 11・12. ビューは所有ロールの権限で参照先を読み（definer）、ポリシーは実行者のセッションで評価する（invoker）。
    // ポリシーの本体が読むマッピングテーブルは、ポリシーの所有ロールの権限で読む。
    await ok(admin, [
      "CREATE TABLE map (role_name VARCHAR, region VARCHAR)",
      `INSERT INTO map VALUES ('QB_${X}', 'east')`,
      `CREATE ROW ACCESS POLICY rap AS (r VARCHAR) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM ${db}.s.map m WHERE m.role_name = CURRENT_ROLE() AND m.region = r)`,
      "CREATE VIEW vw AS SELECT id, region FROM t",
      `GRANT SELECT ON VIEW vw TO ROLE qb_${X}`,
    ]);
    const viaView = `SELECT id FROM ${db}.s.vw ORDER BY id`;
    expect((await rows(bob, viaView)).rows).toEqual([[1], [2]]);
    await fails(bob, count, "OBJECT_NOT_FOUND");
    await ok(admin, ["ALTER TABLE t ADD ROW ACCESS POLICY rap ON (region)"]);
    expect((await rows(bob, viaView)).rows).toEqual([[1]]);
    expect((await rows(admin, "SELECT id FROM vw ORDER BY id")).rows).toEqual([]);
    await fails(bob, `SELECT * FROM ${db}.s.map`, "OBJECT_NOT_FOUND");
    await ok(admin, ["ALTER TABLE t DROP ROW ACCESS POLICY rap"]);

    // 14. 作成と置き換えの区別: 置き換えには既存のものの OWNERSHIP が要る。システムロールは置き換えられない。
    // ポリシーの割り当てには、ポリシーの APPLY と対象の OWNERSHIP が要る。
    await ok(admin, [`GRANT CREATE VIEW ON SCHEMA ${db}.s TO ROLE qb_${X}`, "CREATE VIEW av AS SELECT 1 AS x", `GRANT SELECT ON VIEW av TO ROLE qb_${X}`]);
    await ok(bob, [`CREATE VIEW ${db}.s.bv AS SELECT 1 AS x`, `CREATE OR REPLACE VIEW ${db}.s.bv AS SELECT 2 AS x`]);
    await fails(bob, `CREATE OR REPLACE VIEW ${db}.s.av AS SELECT 2 AS x`, "INSUFFICIENT_PRIVILEGES");
    await fails(admin, "CREATE OR REPLACE ROLE SYSADMIN", "SYSTEM_OBJECT_PROTECTED");
    await ok(admin, ["CREATE MASKING POLICY mp AS (v NUMBER) RETURNS NUMBER -> v"]);
    const setMask = `ALTER TABLE ${db}.s.t2 MODIFY COLUMN id SET MASKING POLICY ${db}.s.mp`;
    await fails(bob, setMask, "OBJECT_NOT_FOUND");
    await ok(admin, [`GRANT APPLY ON MASKING POLICY mp TO ROLE qa_${X}`, `GRANT APPLY ON MASKING POLICY mp TO ROLE qb_${X}`]);
    await ok(bob, [`GRANT SELECT ON TABLE ${db}.s.t2 TO ROLE qa_${X}`]);
    await fails(alice, setMask, "INSUFFICIENT_PRIVILEGES");
    await ok(bob, [setMask, `ALTER TABLE ${db}.s.t2 MODIFY COLUMN id UNSET MASKING POLICY`]);

    // 15. 名前の衝突: 見えないものと同じ名前の作成は OBJECT_ALREADY_EXISTS（IF NOT EXISTS でも）。DROP・ALTER の
    // IF EXISTS は見えないものをないものとして扱い、何もせずに成功する。
    await ok(admin, ["CREATE VIEW hidden AS SELECT 1 AS x"]);
    await fails(bob, `CREATE VIEW ${db}.s.hidden AS SELECT 1 AS x`, "OBJECT_ALREADY_EXISTS");
    await fails(bob, `CREATE VIEW IF NOT EXISTS ${db}.s.hidden AS SELECT 1 AS x`, "OBJECT_ALREADY_EXISTS");
    await ok(bob, [`DROP VIEW IF EXISTS ${db}.s.hidden`, `ALTER VIEW IF EXISTS ${db}.s.hidden SET COMMENT = 'x'`]);
    await fails(bob, `DROP VIEW ${db}.s.hidden`, "OBJECT_NOT_FOUND");
    expect(pick(await rows(admin, `SHOW VIEWS LIKE 'HIDDEN' IN SCHEMA ${db}.s`), "name", "comment")).toEqual([["HIDDEN", null]]);

    // 13. 文の開始時に固定するもの: 取り消したロールは次の文から使えない。主ロールが取り消されていれば文を拒否する。
    await ok(bob, ["USE SECONDARY ROLES ALL"]);
    expect((await rows(bob, count)).rows).toEqual([[2]]);
    await ok(admin, [`REVOKE ROLE qc_${X} FROM USER qb_u_${X}`]);
    await fails(bob, count, "OBJECT_NOT_FOUND");
    await ok(admin, [`REVOKE ROLE qb_${X} FROM USER qb_u_${X}`]);
    await fails(bob, "SHOW ROLES", "OBJECT_NOT_FOUND");

    await ok(admin, [`DROP DATABASE ${db}`, `DROP WAREHOUSE qw_${X}`]);
  });

  it("仕様書 §6.3 のウェアハウスの状態", { timeout: TIMEOUT }, async () => {
    const open = async (user: string) => {
      const res = await post("/v1/sessions", { user });
      expect(res.status, user).toBe(201);
      const token = ((await res.json()) as { token: string }).token;
      return { as: sqlAs(token), token };
    };
    type As = ReturnType<typeof sqlAs>;
    const X = RUN;
    const label = (sql: string) => `§6.3 ${sql.replaceAll(X, "<run>").replaceAll(X.toLowerCase(), "<run>")}`;
    const ok = async (as: As, script: string[]) => {
      for (const q of script) expect((await as(label(q), q)).status, q).toBe(200);
    };
    const fails = async (as: As, q: string, code: string) => expect(await as(label(q), q), q).toMatchObject({ code });
    const { as: admin, token: adminToken } = await open("ADMIN");
    const show = (name: string) => `SHOW WAREHOUSES LIKE '${name}'`;
    const state = async (name: string) => pick(await admin(label(show(name)), show(name)), "state")?.[0]?.[0];
    /** 状態が変わるまで待つ（待つ間の問い合わせは記録しない。回数がターゲットで違うので）。 */
    const waitFor = async (name: string, expected: string, ms = 90_000) => {
      const until = Date.now() + ms;
      for (;;) {
        const res = await post("/v1/sql", { sql: show(name) }, { authorization: `Bearer ${adminToken}` });
        const body = (await res.json()) as { columns: { name: string }[]; rows: unknown[][] };
        const i = body.columns.findIndex((c) => c.name === "state");
        if (body.rows[0]?.[i] === expected) return;
        if (Date.now() > until) throw new Error(`${name} did not become ${expected}`);
        await new Promise((r) => setTimeout(r, 200));
      }
    };
    const hot = `LW_${X}`;
    const cold = `LC_${X}`;

    // 作成で起動する。INITIALLY_SUSPENDED なら起動しない。
    await ok(admin, ["USE ROLE ACCOUNTADMIN", `CREATE WAREHOUSE ${hot} AUTO_SUSPEND = 60`]);
    expect(await state(hot)).toBe("STARTED");
    await ok(admin, [`CREATE WAREHOUSE ${cold} INITIALLY_SUSPENDED = TRUE AUTO_RESUME = FALSE`]);
    expect(await state(cold)).toBe("SUSPENDED");

    // 制御プレーンの文では起動しない。AUTO_RESUME = FALSE なら、停止中のクエリは WAREHOUSE_SUSPENDED。
    await ok(admin, [`USE WAREHOUSE ${cold}`, `DESCRIBE WAREHOUSE ${cold}`, `SHOW GRANTS ON WAREHOUSE ${cold}`]);
    expect(await state(cold)).toBe("SUSPENDED");
    await fails(admin, "SELECT 1", "WAREHOUSE_SUSPENDED");
    expect(await state(cold)).toBe("SUSPENDED");
    // AUTO_RESUME = TRUE なら、クエリで自動起動する。
    await ok(admin, [`ALTER WAREHOUSE ${cold} SET AUTO_RESUME = TRUE`, "SELECT 1"]);
    expect(await state(cold)).toBe("STARTED");

    // SUSPEND と RESUME。状態に合わない操作は INVALID_STATE。
    await ok(admin, [`ALTER WAREHOUSE ${cold} SUSPEND`]);
    expect(await state(cold)).toBe("SUSPENDED");
    await fails(admin, `ALTER WAREHOUSE ${cold} SUSPEND`, "INVALID_STATE");
    await ok(admin, [`ALTER WAREHOUSE ${cold} RESUME`]);
    expect(await state(cold)).toBe("STARTED");
    await fails(admin, `ALTER WAREHOUSE ${cold} RESUME`, "INVALID_STATE");
    await ok(admin, [`ALTER WAREHOUSE ${cold} RESUME IF SUSPENDED`, `ALTER WAREHOUSE IF EXISTS NONE_${X} SUSPEND`]);

    // 起動・停止には OPERATE が要る（USAGE だけでは INSUFFICIENT_PRIVILEGES）。
    await ok(admin, [
      `CREATE ROLE lr_${X}`,
      `GRANT USAGE ON WAREHOUSE ${cold} TO ROLE lr_${X}`,
      `CREATE USER lu_${X} EXTERNAL_ID = (ISSUER = 'https://contract.example.test' SUBJECT = 'lu-${X.toLowerCase()}') DEFAULT_ROLE = lr_${X}`,
      `GRANT ROLE lr_${X} TO USER lu_${X}`,
    ]);
    const { as: operator } = await open(`LU_${X}`);
    await fails(operator, `ALTER WAREHOUSE ${cold} SUSPEND`, "INSUFFICIENT_PRIVILEGES");
    await ok(admin, [`GRANT OPERATE ON WAREHOUSE ${cold} TO ROLE lr_${X}`]);
    await ok(operator, [`ALTER WAREHOUSE ${cold} SUSPEND`]);
    expect(await state(cold)).toBe("SUSPENDED");

    // 最後の文の終了から AUTO_SUSPEND 秒で止まる。SELECT 1 は結果キャッシュのヒットなので
    // ウェアハウスを起動せず SUSPENDED のまま。続けて未実行の SELECT 2 で自動起動を確かめる。
    await ok(admin, [`USE WAREHOUSE ${hot}`, "SELECT 1"]);
    await waitFor(hot, "SUSPENDED");
    expect(await state(hot)).toBe("SUSPENDED");
    await ok(admin, ["SELECT 1"]);
    expect(await state(hot)).toBe("SUSPENDED");
    await ok(admin, ["SELECT 2"]);
    expect(await state(hot)).toBe("STARTED");

    // サイズの変更（仕様書 §6.2。1A-03のステップ3）: 新しいサイズのインスタンスを起動して切り替え、前のサイズを止める。
    // 2つのインスタンスが同時に動いた時間を SHOW WAREHOUSES に出す（値は実行ごとに違うので、数であることだけを見る）。
    // 起動確認にはキャッシュ済みの SELECT 1 ではなく、未実行の SQL（SELECT 3）を使う。
    await ok(admin, [`ALTER WAREHOUSE ${hot} SET WAREHOUSE_SIZE = SMALL`, "SELECT 3"]);
    const resized = await admin(label(show(hot)), show(hot));
    expect(pick(resized, "state", "size", "resize_overlap_since")).toEqual([["STARTED", "SMALL", null]]);
    expect(typeof pick(resized, "last_resize_overlap_ms")?.[0]?.[0]).toBe("number");
    // 停止中のサイズの変更は、次の起動から使う。ここも未実行の SQL（SELECT 4）で起動を確かめる。
    await ok(admin, [`ALTER WAREHOUSE ${hot} SUSPEND`, `ALTER WAREHOUSE ${hot} SET WAREHOUSE_SIZE = XSMALL`, "SELECT 4"]);
    expect(pick(await admin(label(show(hot)), show(hot)), "state", "size")).toEqual([["STARTED", "XSMALL"]]);

    // 費用の上限（仕様書 §6.4。1A-03のステップ4）: どちらのターゲットも同じ上限（scripts/contracts.sh）を記録し、
    // ACCOUNTADMIN だけが SHOW LIMITS で見られる。保存量は、前の手順の INSERT でエンジンが書いたバイト数を数えている
    // （使用量は実行ごとに違うので、記録には残さず、形だけを見る）。
    await fails(operator, "ALTER OPERATION '00000000-0000-7000-8000-000000000000' RECONCILE", "INSUFFICIENT_PRIVILEGES");
    await fails(admin, "ALTER OPERATION '00000000-0000-7000-8000-000000000000' RECONCILE", "OBJECT_NOT_FOUND");
    await fails(operator, "SHOW LIMITS", "INSUFFICIENT_PRIVILEGES");
    const limits = await admin(label("SHOW LIMITS"), "SHOW LIMITS");
    expect(pick(limits, "name", "limit", "unit")).toEqual([
      ["running_instances", 16, "instances"],
      ["daily_run_time", 86_400, "seconds"],
      ["storage", 10_737_418_240, "bytes"],
      ["quarantined_storage", null, "bytes"],
      ["oldest_unsettled_operation", null, "seconds"],
      ["warm_pool", 0, "instances"],
    ]);
    const used = Object.fromEntries((pick(limits, "name", "used") ?? []).map(([n, u]) => [String(n), Number(u)]));
    expect(used.running_instances).toBeGreaterThanOrEqual(1);
    expect(used.storage).toBeGreaterThan(0);

    await ok(admin, [`DROP USER lu_${X}`, `DROP ROLE lr_${X}`, `DROP WAREHOUSE ${cold}`, `DROP WAREHOUSE ${hot}`]);
  });

  it("仕様書 §9.12 の INFORMATION_SCHEMA は有効な権限で絞った行だけを返す", { timeout: TIMEOUT }, async () => {
    const res = await post("/v1/sessions", { user: "ADMIN" });
    expect(res.status).toBe(201);
    const token = ((await res.json()) as { token: string }).token;
    const as = sqlAs(token);
    const db = `MD_${RUN}`;
    const role = `MR_${RUN}`;
    const wh = `MW_${RUN}`;
    const run = (q: string) => as(`metadata ${q.replaceAll(RUN, "<run>")}`, q);
    const ok = async (...queries: string[]) => {
      for (const q of queries) expect(await run(q), q).toMatchObject({ status: 200 });
    };
    const check = async (q: string, rows: unknown[][]) => {
      expect(await run(q), q).toMatchObject({ status: 200, route: "warehouse", rows });
    };
    await ok(
      "USE ROLE ACCOUNTADMIN",
      "USE SECONDARY ROLES NONE",
      `CREATE WAREHOUSE ${wh}`,
      `USE WAREHOUSE ${wh}`,
      `CREATE DATABASE ${db}`,
      `CREATE SCHEMA ${db}.S`,
      `USE SCHEMA ${db}.S`,
      "CREATE TABLE orders (id INT NOT NULL, item VARCHAR(25))",
      "CREATE TABLE hidden (private_id INT)",
      "CREATE SECURE VIEW items AS SELECT private_id AS id FROM hidden",
      `CREATE ROLE ${role}`,
      `GRANT ROLE ${role} TO USER ADMIN`,
      `GRANT USAGE ON WAREHOUSE ${wh} TO ROLE ${role}`,
      `GRANT USAGE ON DATABASE ${db} TO ROLE ${role}`,
      `GRANT USAGE ON SCHEMA ${db}.S TO ROLE ${role}`,
      `GRANT SELECT ON TABLE orders TO ROLE ${role}`,
      `GRANT SELECT ON VIEW items TO ROLE ${role}`,
    );
    await check("SELECT COUNT(view_definition) FROM information_schema.views", [[1]]);
    expect(await sqlWithOperation(token, "reject metadata in CTAS",
      "CREATE TABLE extract_meta AS SELECT table_name FROM information_schema.tables", uuid7()))
      .toMatchObject({ code: "FEATURE_NOT_SUPPORTED" });
    await ok(`USE ROLE ${role}`);
    await check(`SELECT COUNT(*) FROM ${db}.information_schema.databases WHERE database_name = '${db}'`, [[1]]);
    await check("SELECT schema_name FROM information_schema.schemata", [["S"]]);
    await check("SELECT table_name, table_type FROM information_schema.tables ORDER BY table_name",
      [["ITEMS", "VIEW"], ["ORDERS", "BASE TABLE"]]);
    await check(`SELECT c.column_name, c.ordinal_position, c.is_nullable, c.character_maximum_length
      FROM information_schema.columns c JOIN information_schema.tables t ON t.table_name = c.table_name
      WHERE t.table_type = 'BASE TABLE' ORDER BY c.ordinal_position`, [["ID", 1, "NO", null], ["ITEM", 2, "YES", 25]]);
    await check("SELECT table_name, is_secure, view_definition FROM information_schema.views", [["ITEMS", "YES", null]]);
    await check(`SELECT table_name FROM information_schema.table_privileges
      WHERE grantee = '${role}' AND privilege_type = 'SELECT' ORDER BY table_name`, [["ITEMS"], ["ORDERS"]]);
    await check(`SELECT COUNT(*) FROM information_schema.applicable_roles WHERE role_name = '${role}'`, [[1]]);
    await check("SELECT COUNT(*) FROM information_schema.enabled_roles WHERE role_name = 'ACCOUNTADMIN'", [[0]]);
    // REVOKE の前の結果を再取得できるページは作らない。
    const page = await post("/v1/sql", {
      sql: "SELECT table_name FROM information_schema.tables ORDER BY table_name", page_size: 1,
    }, { authorization: `Bearer ${token}` });
    expect(page.headers.get("x-shirokuma-next-page")).toBeNull();
    expect(await normalize("metadata page", page)).toMatchObject({ status: 200, rows: [["ITEMS"], ["ORDERS"]] });
    await ok("USE ROLE ACCOUNTADMIN", `REVOKE SELECT ON TABLE orders FROM ROLE ${role}`, `USE ROLE ${role}`);
    await check("SELECT table_name FROM information_schema.tables", [["ITEMS"]]);
    await check("SELECT column_name FROM information_schema.columns WHERE table_name = 'ORDERS'", []);
    await ok("USE ROLE ACCOUNTADMIN", `DROP DATABASE ${db}`, `DROP ROLE ${role}`, `DROP WAREHOUSE ${wh}`);
  });

  it("仕様書 §5.3・§6.3 の同時実行・キュー・時間の上限・中断", { timeout: TIMEOUT }, async () => {
    const open = async (user: string) => {
      const res = await post("/v1/sessions", { user });
      expect(res.status, user).toBe(201);
      const token = ((await res.json()) as { token: string }).token;
      return { as: sqlAs(token), token };
    };
    type As = ReturnType<typeof sqlAs>;
    const X = RUN;
    const label = (sql: string) => `§6.3 queue ${sql.replaceAll(X, "<run>").replaceAll(X.toLowerCase(), "<run>")}`;
    const ok = async (as: As, script: string[]) => {
      for (const q of script) expect((await as(label(q), q)).status, q).toBe(200);
    };
    const { as: admin, token: adminToken } = await open("ADMIN");
    const { as: other, token: otherToken } = await open("ADMIN");
    const wh = `QW_${X}`;
    // 中断しなければ終わらない重い問い合わせ（100行の5つの直積）。
    const values = `(VALUES ${Array.from({ length: 100 }, (_, i) => `(${i})`).join(", ")})`;
    const heavy = `SELECT SUM(a.x + b.x + c.x + d.x + e.x) FROM ${values} AS a (x), ${values} AS b (x), ${values} AS c (x), ${values} AS d (x), ${values} AS e (x)`;
    const heavyLabel = "§6.3 queue <heavy cross join>";
    await ok(admin, ["USE ROLE ACCOUNTADMIN", `CREATE WAREHOUSE ${wh} MAX_CONCURRENCY_LEVEL = 1`, `USE WAREHOUSE ${wh}`]);
    await ok(other, ["USE ROLE ACCOUNTADMIN", `USE WAREHOUSE ${wh}`]);

    const insertTable = `QI_${X}.S.T`;
    await ok(admin, [`CREATE DATABASE QI_${X}`, `CREATE SCHEMA QI_${X}.S`, `CREATE TABLE ${insertTable} (v BIGINT)`]);

    const old = `QI_${X}.S.CANCELLED`;
    await ok(admin, [`CREATE TABLE ${old} (ID BIGINT)`, `INSERT INTO ${old} VALUES (37)`]);
    // 時間の上限（契約テストでは1秒を20ミリ秒に縮めてある）。
    await ok(admin, ["ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 1"]);
    expect(await admin(heavyLabel, heavy)).toMatchObject({ code: "STATEMENT_TIMEOUT" });
    expect(await sqlWithOperation(adminToken, "durable INSERT execution timeout",
      `INSERT INTO ${insertTable} VALUES ((${heavy}))`, uuid7())).toMatchObject({code: "STATEMENT_TIMEOUT"});
    const ctas = `CREATE TABLE QI_${X}.S.HEAVY AS ${heavy.replace(" FROM ", " AS TOTAL FROM ")}`;
    expect(await sqlWithOperation(adminToken, "CTAS execution timeout", ctas, uuid7()))
      .toMatchObject({code: "STATEMENT_TIMEOUT"});
    const replacement = ctas.replace("CREATE TABLE", "CREATE OR REPLACE TABLE").replace(".HEAVY AS", ".CANCELLED AS");
    expect(await sqlWithOperation(adminToken, "replacement CTAS execution timeout", replacement, uuid7()))
      .toMatchObject({code: "STATEMENT_TIMEOUT"});
    // 中断できなかった場合の安全網（30秒相当）。
    await ok(admin, ["ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 1500"]);

    // MAX_CONCURRENCY_LEVEL = 1 で重い問い合わせが枠を持つ間、ほかの文はキューで待ち、上限を超えたら QUEUE_TIMEOUT。
    const running = post("/v1/sql", { sql: heavy }, { authorization: `Bearer ${adminToken}` });
    await new Promise((r) => setTimeout(r, 1_000));
    await ok(other, ["ALTER SESSION SET STATEMENT_QUEUED_TIMEOUT_IN_SECONDS = 1"]);
    expect(await other(label("SELECT 1"), "SELECT 1")).toMatchObject({ code: "QUEUE_TIMEOUT" });

    expect(await sqlWithOperation(otherToken, "durable INSERT queue timeout",
      `INSERT INTO ${insertTable} VALUES (7)`, uuid7())).toMatchObject({code: "QUEUE_TIMEOUT"});

    expect(await sqlWithOperation(otherToken, "CTAS queue timeout",
      `CREATE TABLE QI_${X}.S.QUEUED AS SELECT 1 AS ID`, uuid7())).toMatchObject({code: "QUEUE_TIMEOUT"});

    expect(await sqlWithOperation(otherToken, "replacement CTAS queue timeout", replacement, uuid7()))
      .toMatchObject({code: "QUEUE_TIMEOUT"});
    // ABORT ALL QUERIES は実行中の文を QUERY_CANCELLED にする。
    await ok(other, [`ALTER WAREHOUSE ${wh} ABORT ALL QUERIES`]);
    const aborted = await running;
    const body = (await aborted.json()) as { code?: string };
    transcript.push({ step: heavyLabel, status: aborted.status, ...(body.code === undefined ? {} : { code: body.code }) });
    expect(body.code).toBe("QUERY_CANCELLED");
    await ok(other, ["ALTER SESSION UNSET STATEMENT_QUEUED_TIMEOUT_IN_SECONDS", "SELECT 1"]);

    const role = `qr_${X}`;
    const name = `qu_${X}`;
    await ok(admin, [`CREATE ROLE ${role}`, `CREATE USER ${name} EXTERNAL_ID = (ISSUER = 'https://contract.example.test' SUBJECT = 'qu-${X}') DEFAULT_ROLE = ${role}`,
      `GRANT ROLE ${role} TO USER ${name}`, `GRANT USAGE ON WAREHOUSE ${wh} TO ROLE ${role}`]);
    const operator = await open(name.toUpperCase());
    await ok(operator.as, [`USE WAREHOUSE ${wh}`]);
    await ok(admin, ["ALTER SESSION SET QUERY_TAG = 'target-run'"]);
    const active = async (token: string) => {
      const res = await fetch(`${BASE}/v1/queries/active`, {headers: base({authorization: `Bearer ${token}`})});
      expect(res.status).toBe(200);
      return ((await res.json()) as {queries: {query_tag:string; query_id:string}[]}).queries;
    };
    for (const asOwner of [true, false]) {
      const work = post("/v1/sql", {sql: heavy}, {authorization: `Bearer ${adminToken}`});
      let id: string | undefined;
      for (let i = 0; i < 100 && !id; i++) {
        id = (await active(adminToken)).find(q => q.query_tag === "target-run")?.query_id;
        if (!id) await new Promise(r => setTimeout(r, 30));
      }
      expect(id).toBeTruthy();
      const cancel = `SELECT SYSTEM$CANCEL_QUERY('${id}')`;
      if (asOwner) {
        expect(await active(operator.token)).not.toContainEqual(expect.objectContaining({query_id: id}));
        expect(await operator.as("unauthorized cancellation", cancel)).toMatchObject({code: "OBJECT_NOT_FOUND"});
      } else {
        await ok(admin, [`GRANT OPERATE ON WAREHOUSE ${wh} TO ROLE ${role}`]);
      }
      expect(await (asOwner ? other : operator.as)("targeted cancellation", cancel)).toMatchObject({status: 200});
      const cancelled = await work;
      expect(await cancelled.json()).toMatchObject({code: "QUERY_CANCELLED"});
      expect(cancelled.headers.get("x-shirokuma-query-id")).toBe(id);
    }
    for (const sql of [
      ctas.replace(".HEAVY AS", ".CANCELLED_NEW AS"),
      replacement,
    ]) {
      const pending = post("/v1/sql", {
        sql, operation_id: uuid7(),
      }, {authorization: `Bearer ${adminToken}`});
      // Observe the long SELECT after the short planning and physical inspection stages.
      await new Promise(resolve => setTimeout(resolve, 1_000));
      const current = (await active(adminToken)).find(q => q.query_tag === "target-run");
      expect(current).toBeDefined();
      expect(await other("cancel CTAS", `SELECT SYSTEM$CANCEL_QUERY('${current!.query_id}')`))
        .toMatchObject({status: 200});
      expect(await (await pending).json()).toMatchObject({code: "QUERY_CANCELLED"});
    }
    expect((await admin("cancelled replacement preserves original", `SELECT ID FROM ${old}`)).rows).toEqual([[37]]);
    await ok(admin, [`DROP USER ${name}`, `DROP ROLE ${role}`]);
    expect((await admin("timed out INSERTs leave no rows", `SELECT v FROM ${insertTable}`)).rows).toEqual([]);
    await ok(admin, [`DROP DATABASE QI_${X}`, `DROP WAREHOUSE ${wh}`]);
  });

  afterAll(() => {
    if (OUT !== undefined) writeFileSync(OUT, `${JSON.stringify(transcript, null, 2)}\n`);
  });
});
