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

/**
 * 利用者のトークンで文を送る。返す値には制御プレーンの結果（JSON）の行も入れる。記録（突き合わせ）に行を残すのは
 * `keepRows` を付けた手順だけ（実行ごとに変わる名前やIDを含まない結果に限る）。
 */
function sqlAs(token: string) {
  return async (step: string, sql: string, keepRows = false): Promise<Step> => {
    const res = await post("/v1/sql", { sql }, { authorization: `Bearer ${token}` });
    const type = res.headers.get("content-type") ?? "";
    if (type.startsWith("application/json")) {
      const body = (await res.json()) as { code?: string; route?: string; rows?: unknown[][] };
      const s: Step = { step, status: res.status };
      if (body.code !== undefined) s.code = body.code;
      if (body.route !== undefined) s.route = body.route;
      transcript.push(keepRows && body.rows !== undefined ? { ...s, rows: body.rows } : s);
      return body.rows === undefined ? s : { ...s, rows: body.rows };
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

    // ウェアハウスの属性と改名（段階1Aの1A-02の2）。属性の変更は MODIFY、改名は OWNERSHIP。起動・停止・中断は1A-03。
    expect((await admin("alter warehouse set", `ALTER WAREHOUSE wh_${RUN} SET AUTO_SUSPEND = 120 COMMENT = 'contract'`)).status).toBe(200);
    const warehouses = await admin("show altered warehouse", `SHOW WAREHOUSES LIKE 'WH_${RUN}'`);
    expect(warehouses.rows?.map((r) => [r[4], r[10]])).toEqual([[120, "contract"]]);
    expect(await admin("alter warehouse size not available", `ALTER WAREHOUSE wh_${RUN} SET WAREHOUSE_SIZE = LARGE`)).toMatchObject({
      code: "WAREHOUSE_SIZE_NOT_AVAILABLE",
    });
    expect(await user("user alter warehouse", `ALTER WAREHOUSE wh_${RUN} SET COMMENT = 'x'`)).toMatchObject({ status: 403, code: "INSUFFICIENT_PRIVILEGES" });
    expect(await admin("suspend warehouse", `ALTER WAREHOUSE wh_${RUN} SUSPEND`)).toMatchObject({ status: 501, code: "FEATURE_NOT_SUPPORTED" });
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
    expect((await admin("column comment", `ALTER TABLE db_${RUN}.s.notes ALTER COLUMN body COMMENT 'text'`)).status).toBe(200);
    const notesDesc = await admin("describe commented table", `DESCRIBE TABLE db_${RUN}.s.notes`);
    expect(notesDesc.rows?.map((r) => [r[0], r[7]])).toEqual([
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
    expect(await admin("set not null", `ALTER TABLE ${cols} ALTER COLUMN id SET NOT NULL`)).toMatchObject({ status: 501, code: "FEATURE_NOT_SUPPORTED" });
    expect((await admin("drop column", `ALTER TABLE ${cols} DROP COLUMN note`)).status).toBe(200);
    // 数値の値は結果の形式で比べにくいので、件数で読めることを確かめる。
    expect((await admin("select after drop column", `SELECT COUNT(id), COUNT(title), COUNT(price) FROM ${cols}`)).rows).toEqual([[2, 2, 2]]);
    const colsDesc = await admin("describe changed table", `DESCRIBE TABLE ${cols}`);
    expect(colsDesc.rows?.map((r) => [r[0], r[1], r[3]])).toEqual([
      ["ID", "INT", "Y"],
      ["TITLE", "VARCHAR(20)", "Y"],
      ["PRICE", "NUMBER(12,2)", "Y"],
    ]);
    expect(await user("user alter columns", `ALTER TABLE ${cols} ADD COLUMN x NUMBER`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect(await sqlWithOperation(adminToken, "column change with operation id", `ALTER TABLE ${cols} ADD COLUMN y NUMBER`, uuid7())).toMatchObject({
      status: 501,
      code: "FEATURE_NOT_SUPPORTED",
    });
    expect((await admin("drop column table", `DROP TABLE ${cols}`)).status).toBe(200);

    // CREATE TABLE の列のマスキングポリシー: 公開と同時に割り当てる。
    expect((await admin("create table with masking", `CREATE TABLE db_${RUN}.s.masked (id INT, secret VARCHAR WITH MASKING POLICY db_${RUN}.s.hide)`)).status).toBe(200);
    expect((await admin("insert masked", `INSERT INTO db_${RUN}.s.masked VALUES (1, 's')`)).rows).toEqual([[1]]);
    expect((await admin("describe masked", `DESCRIBE TABLE db_${RUN}.s.masked`)).rows?.map((r) => r[8])).toEqual([null, `DB_${RUN.toUpperCase()}.S.HIDE`]);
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
    const created = await sqlWithOperation(adminToken, "create role with operation id", `CREATE ROLE op_${RUN}`, op);
    expect(created).toMatchObject({ status: 200, operation: op });
    expect(await sqlWithOperation(adminToken, "resend the same operation", `CREATE ROLE op_${RUN}`, op)).toMatchObject({ status: 200, operation: op });
    expect(await sqlWithOperation(adminToken, "reuse the operation id", `CREATE ROLE op2_${RUN}`, op)).toMatchObject({ status: 409, code: "OPERATION_ID_CONFLICT" });
    const shown = await admin("show own operation", `SHOW OPERATIONS ID = '${op}'`);
    expect(shown.status).toBe(200);
    expect(shown.rows?.map((r) => [r[0], r[1], r[2], r[5]])).toEqual([[op, "CREATE ROLE", "COMMITTED", "NONE"]]);
    expect(await user("show another user's operation", `SHOW OPERATIONS ID = '${op}'`)).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect(await sqlWithOperation(userToken, "warehouse statement with operation id", "SELECT 1", uuid7())).toMatchObject({ status: 501, code: "FEATURE_NOT_SUPPORTED" });

    // REVOKE → 拒否（REVOKE が成功を返した後の文は、エンジンに届く前に拒否される）。
    expect((await admin("revoke", `REVOKE SELECT ON TABLE db_${RUN}.s.people FROM ROLE r_${RUN}`)).status).toBe(200);
    const denied = await user("user select after revoke", `SELECT id, email FROM db_${RUN}.s.people ORDER BY id`);
    expect(denied).toMatchObject({ status: 404, code: "OBJECT_NOT_FOUND" });
    expect((await admin("revoke warehouse", `REVOKE USAGE ON WAREHOUSE wh_${RUN} FROM ROLE r_${RUN}`)).status).toBe(200);
    expect(await user("user select without warehouse", "SELECT 1")).toMatchObject({ status: 400, code: "NO_CURRENT_WAREHOUSE" });

    // 使えなくなった既定値（USAGE を取り消したウェアハウス）は空にして、ログインは成功させる（仕様書 §5.1）。
    const withoutWarehouse = await openSession(cookie);
    expect(withoutWarehouse.status).toBe(201);
    expect(withoutWarehouse.session).toMatchObject({ role: `R_${RUN}`, warehouse: null, database: `DB_${RUN}`, schema: "S" });

    if (OUT !== undefined) writeFileSync(OUT, `${JSON.stringify(transcript, null, 2)}\n`);
  });
});
