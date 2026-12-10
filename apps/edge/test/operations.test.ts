// 制御プレーンの文の操作ID と SHOW OPERATIONS（段階1Aの1A-01、仕様書 §3.6.1・§3.6.7）。
import { describe, expect, it } from "vitest";
import { insertOutcome } from "../src/account/service";
import { uuid7 } from "../src/core/wasm";
import { Harness, standardSetup } from "./harness";

function withOp(h: Harness, token: string, sql: string, operation_id: unknown) {
  return h.app.request("/v1/sql", {
    method: "POST",
    headers: { authorization: `Bearer ${token}` },
    body: JSON.stringify({ sql, operation_id }),
  });
}

describe("制御プレーンの文の操作ID", () => {
  it("同じ操作IDの再送は最初の結果を返し、SHOW OPERATIONS で状態を照会できる", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const op = uuid7();
    const first = await withOp(h, admin, "CREATE ROLE ops_r", op);
    expect(first.status).toBe(200);
    const body = (await first.json()) as { operation?: string };
    expect(body.operation).toBe(op);
    const head = h.log.head();
    const again = await withOp(h, admin, "CREATE ROLE ops_r", op);
    expect(again.status).toBe(200);
    expect(((await again.json()) as { operation?: string }).operation).toBe(op);
    expect(h.log.head()).toBe(head);
    // 同じ操作IDで違う文。
    const conflict = await withOp(h, admin, "CREATE ROLE ops_other", op);
    expect(conflict.status).toBe(409);
    expect(((await conflict.json()) as { code: string }).code).toBe("OPERATION_ID_CONFLICT");

    // 操作IDのない書き込みも、エッジが作った操作IDで記録される。
    const plain = (await (await h.ok(admin, "CREATE ROLE ops_plain")).json()) as { operation?: string };
    expect(plain.operation).toMatch(/^[0-9a-f-]{36}$/);
    const show = (await (await h.ok(admin, "SHOW OPERATIONS LIKE 'CREATE ROLE'")).json()) as { rows: unknown[][] };
    expect(show.rows.map((r) => r[0])).toEqual(expect.arrayContaining([op, plain.operation]));
    const byId = (await (await h.ok(admin, `SHOW OPERATIONS ID = '${op}'`)).json()) as { rows: unknown[][] };
    expect(byId.rows[0]?.slice(1, 3)).toEqual(["CREATE ROLE", "COMMITTED"]);
    // ALICE（MONITOR EXECUTION なし）には ADMIN の操作は見えない。
    expect((await h.sql(alice, `SHOW OPERATIONS ID = '${op}'`)).status).toBe(404);
  });

  it("形の違う操作IDと、ウェアハウスの文の操作IDは断る", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    expect((await withOp(h, admin, "CREATE ROLE x", "nope")).status).toBe(400);
    expect((await withOp(h, admin, "CREATE ROLE x", 7)).status).toBe(400);
    const notV7 = "00000000-0000-4000-8000-000000000000";
    expect(((await (await withOp(h, admin, "CREATE ROLE x", notV7)).json()) as { code: string }).code).toBe("INVALID_PARAMETER_VALUE");
    const wh = await withOp(h, alice, "SELECT id FROM orders", uuid7());
    expect(wh.status).toBe(501);
    expect(((await wh.json()) as { code: string }).code).toBe("FEATURE_NOT_SUPPORTED");
    expect(h.warehouseCalls).toBe(0);
  });
});

it("serializes retries through preparation and resumes the durable lease after restart", async () => {
  const h = new Harness();
  await standardSetup(h);
  const record = h.log.entries.find((entry) => entry.type === "execute" && entry.sql === "CREATE WAREHOUSE wh");
  if (record?.type !== "execute") throw new Error("missing admin session");
  const operation = uuid7();
  const sql = "INSERT INTO sales.raw.orders (id) VALUES (1)";
  const epochs: number[] = [];
  let active = 0;
  let inspections = 0;
  const run = (id: string) => h.account.withInsertLease(record.session, sql, id, async (target) => {
    inspections++;
    return { ...target, table_uuid: "test-uuid", schema_id: 0, snapshot_id: null, prefixes: ["test/data/op"] };
  }, async (work) => {
    if (work.kind !== "prepare_insert") throw new Error("expected lease");
    expect(++active).toBe(1);
    epochs.push(work.epoch);
    await Promise.resolve();
    active--;
  });
  await Promise.all([run(operation), run(operation.toUpperCase())]);
  h.restartAccount();
  await run(operation);
  expect(inspections).toBe(1);
  expect(epochs).toEqual([1, 2, 3]);
});

it("retains exact INSERT counts and distinguishes missing counts, failure and unknown", () => {
  const outcome = (state: string, result: string | null) => insertOutcome({ state, result });
  expect(outcome("COMMITTED", "9007199254740993")).toEqual({ state: "COMMITTED", rows: "9007199254740993" });
  expect(outcome("COMMITTED", null)).toEqual({ state: "COMMITTED", rows: null });
  expect(outcome("UNKNOWN", "2")).toEqual({ state: "UNKNOWN" });
  const body = { code: "INVALID_PARAMETER_VALUE", sqlstate: "22023", message: "bad value" };
  expect(outcome("FAILED", JSON.stringify({ status: 400, body }))).toEqual({ state: "FAILED", error: { status: 400, ...body } });
  expect(outcome("FAILED", "2")).toMatchObject({ state: "FAILED", error: { code: "COMMIT_CONFLICT" } });
});
