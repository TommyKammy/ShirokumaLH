// 制御プレーンの文の操作ID と SHOW OPERATIONS（段階1Aの1A-01、仕様書 §3.6.1・§3.6.7）。
import { describe, expect, it, vi } from "vitest";
import { writeOutcome } from "../src/account/service";
import { CoreFailure, uuid7 } from "../src/core/wasm";
import { Harness, errorCode, standardSetup } from "./harness";

function withOp(h: Harness, token: string, sql: string, operation_id: unknown) {
  return h.app.request("/v1/sql", {
    method: "POST",
    headers: { authorization: `Bearer ${token}` },
    body: JSON.stringify({ sql, operation_id }),
  });
}

describe("制御プレーンの文の操作ID", () => {
  it("実行前の分類はセッションを確かめ、対象の存在も権限も返さず文を実行しない", async () => {
    const h = new Harness();
    const { alice } = await standardSetup(h);
    const classify = (sql: unknown, token = alice) => h.app.request("/v1/sql/classify", {
      method: "POST", headers: { authorization: "Bearer " + token }, body: JSON.stringify({ sql }),
    });
    const head = h.log.head();
    expect((await classify("SELECT 1", "invalid")).status).toBe(404);
    expect((await classify(1)).status).toBe(400);
    for (const sql of [
      "/* SELECT */ CREATE ROLE testrole", "REVOKE ROLE r FROM USER u",
      "CREATE TABLE dup LIKE missing", "CREATE OR REPLACE TABLE t AS SELECT 1 AS id",
      "ALTER TABLE t RENAME COLUMN a TO b", "ALTER WAREHOUSE w SUSPEND",
      "INSERT INTO t VALUES (1)", "INSERT INTO t SELECT 1", "TRUNCATE TABLE t",
      "UPDATE t SET a=1", "DELETE FROM t",
    ]) expect(await (await classify(sql)).json(), sql).toEqual({ operation_id_required: true });
    for (const sql of [
      "SHOW OPERATIONS", "USE ROLE analyst", "SELECT 'DELETE FROM t'", "EXPLAIN SELECT 1",
      "SELECT SYSTEM$CANCEL_QUERY('11111111-1111-4111-8111-111111111111')",
      "ALTER OPERATION '" + uuid7() + "' RECONCILE", "ALTER WAREHOUSE w RESUME",
      "ALTER WAREHOUSE w SET WAREHOUSE_SIZE = SMALL", "ALTER WAREHOUSE w UNSET WAREHOUSE_SIZE",
      "ALTER WAREHOUSE w ABORT ALL QUERIES", "SELECT 'unterminated",
    ]) expect(await (await classify(sql)).json(), sql).toEqual({ operation_id_required: false });
    expect(h.log.head()).toBe(head);
    expect(h.warehouseCalls).toBe(0);
  });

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
  const outcome = (state: string, result: string | null) => writeOutcome({ state, result });
  expect(outcome("COMMITTED", "9007199254740993")).toEqual({ state: "COMMITTED", rows: "9007199254740993" });
  expect(outcome("COMMITTED", null)).toEqual({ state: "COMMITTED", rows: null });
  expect(outcome("UNKNOWN", "2")).toEqual({ state: "UNKNOWN" });
  const body = { code: "INVALID_PARAMETER_VALUE", sqlstate: "22023", message: "bad value" };
  expect(outcome("FAILED", JSON.stringify({ status: 400, body }))).toEqual({ state: "FAILED", error: { status: 400, ...body } });
  expect(outcome("FAILED", "2")).toMatchObject({ state: "FAILED", error: { code: "COMMIT_CONFLICT" } });
});

it("ends a replacement cancelled after physical creation and before lease registration", async () => {
  let inspections = 0;
  const h = new Harness({insert: {
    insertStep: async (_warehouse, request) => {
      if (request.stage === "plan_ctas") return JSON.stringify({
        request: request.request, plan: "fixture", columns: [{name: "ID", logical_type: "BIGINT", nullable: true}],
      });
      if (request.stage === "inspect" && ++inspections === 1)
        return JSON.stringify({...request, table_uuid: uuid7(), schema_id: 0, snapshot_id: null, prefixes: ["old/data"]});
      throw new CoreFailure({code: "QUERY_CANCELLED", message: "Cancelled", status: 499, sqlstate: "57014"});
    },
    reconcileData: async () => { throw new Error("No commit should be sent"); },
  }});
  const { admin } = await standardSetup(h);
  const id = uuid7();
  const sql = "CREATE OR REPLACE TABLE orders AS SELECT 1 AS id";
  for (let attempt = 0; attempt < 2; attempt++) {
    expect(await errorCode(await withOp(h, admin, sql, id))).toBe("QUERY_CANCELLED");
    h.restartAccount();
  }
  expect(inspections).toBe(2);
  const shown = await h.ok(admin, `SHOW OPERATIONS ID = '${id}'`);
  expect(await shown.text()).toContain("ENDED_UNPUBLISHED");
});

async function expectLimits(h: Harness, admin: string, seconds: number | null, bytes: number) {
  const { rows } = await (await h.ok(admin, "SHOW LIMITS")).json() as { rows: unknown[][] };
  expect(rows).toContainEqual(["oldest_unsettled_operation", null, seconds, "seconds"]);
  expect(rows).toContainEqual(["quarantined_storage", null, bytes, "bytes"]);
}

it.each(["(id BIGINT)", "AS SELECT 1 AS id"])("counts unknown CREATE TABLE %s without data files", async definition => {
  let now = Date.now();
  const h = new Harness({ clock: () => now, insert: {
    insertStep: async (_warehouse, request) => {
      if (request.stage !== "plan_ctas") throw new Error("Unexpected data step");
      return JSON.stringify({ request: request.request, plan: "fixture",
        columns: [{name: "ID", logical_type: "BIGINT", nullable: true}] });
    },
    reconcileData: async () => { throw new Error("Unexpected data reconciliation"); },
  }});
  const { admin } = await standardSetup(h);
  h.account["physical"].create = async () => { throw new Error("Missing create proof"); };
  const id = uuid7(now);
  const result = await withOp(h, admin, `CREATE TABLE sales.raw.missing ${definition}`, id);
  expect(await errorCode(result)).toBe("OPERATION_OUTCOME_UNKNOWN");
  now += 3_999;
  h.restartAccount();
  await expectLimits(h, admin, 3, 0);
});

it("excludes a confirmed column change waiting for publication", async () => {
  const h = new Harness();
  const { admin, alice } = await standardSetup(h);
  await h.ok(admin, "GRANT OWNERSHIP ON TABLE sales.raw.regions TO ROLE analyst");
  const id = uuid7();
  const physical = h.account["physical"];
  const original = physical.alterColumns.bind(physical);
  physical.alterColumns = async (warehouse, request) => {
    const result = await original(warehouse, request);
    if (request.mode !== "prepare") await h.ok(admin, "REVOKE ROLE analyst FROM USER alice");
    return result;
  };
  await withOp(h, alice, "ALTER TABLE sales.raw.regions DROP COLUMN role_name", id);
  const { rows } = await (await h.ok(admin, `SHOW OPERATIONS ID = '${id}'`)).json() as { rows: unknown[][] };
  expect(rows[0]?.[2]).toBe("CHANGED_UNPUBLISHED");
  await expectLimits(h, admin, null, 0);
});

it("keeps the oldest unknown across restart and advances it after column and INSERT reconciliation", async () => {
  let now = Date.now();
  let sends = 0;
  let committed = false;
  const h = new Harness({clock: () => now, insert: {
    insertStep: async (_warehouse, request) => {
      if (request.stage === "inspect") return JSON.stringify({ ...request, schema_id: 0, snapshot_id: null,
        prefixes: ["fixture/data"], table_uuid: "fixture" });
      if (request.stage === "prepare") {
        const marker = `shirokuma.op.${request.operation.replaceAll("-", "")}.0`;
        return JSON.stringify({ rows: "1", body: JSON.stringify({ updates: [{snapshot: {
          "snapshot-id": 42, "schema-id": 0, "timestamp-ms": 1700000000000, summary: { [marker]: "insert", "added-files-size": "512" },
        }}] }) });
      }
      sends++;
      return '{"kind":"unknown"}';
    },
    reconcileData: async () => committed
      ? '{"kind":"committed","version":{"table_uuid":"fixture","schema_id":0,"snapshot_id":42}}'
      : '{"kind":"unknown"}',
  }});
  const { admin, alice } = await standardSetup(h);
  await expectLimits(h, admin, null, 0);
  const column = uuid7(now);
  const physical = h.account["physical"];
  const original = physical.alterColumns.bind(physical);
  physical.alterColumns = async (warehouse, request) => {
    if (request.mode === "prepare") return original(warehouse, request);
    throw new Error("Lost column response");
  };
  const alter = "ALTER TABLE sales.raw.regions ADD COLUMN extra BIGINT";
  expect(await errorCode(await withOp(h, admin, alter, column))).toBe("OPERATION_OUTCOME_UNKNOWN");
  await expectLimits(h, admin, 0, 0);
  now += 7_000;
  h.restartAccount();
  await expectLimits(h, admin, 7, 0);
  const entry = h.log.entries.find(e => e.type === "execute" && e.sql === "CREATE WAREHOUSE wh");
  if (entry?.type !== "execute") throw new Error("missing admin session");
  const id = uuid7(now);
  const sql = "INSERT INTO sales.raw.orders (id) VALUES (7)";
  await expect(h.account.execute(entry.session, sql, ["read"], id)).rejects.toMatchObject({code: "INSUFFICIENT_PRIVILEGES"});
  expect(await errorCode(await withOp(h, alice, sql, id))).toBe("INSUFFICIENT_PRIVILEGES");
  for (let attempt = 0; attempt < 2; attempt++) {
    expect(await errorCode(await withOp(h, admin, sql, id))).toBe("OPERATION_OUTCOME_UNKNOWN");
    now += 2_000;
    h.restartAccount();
    await expectLimits(h, admin, 9 + attempt * 2, 512);
  }
  await h.ok(admin, `ALTER OPERATION '${column}' RECONCILE`);
  await expectLimits(h, admin, 4, 512);
  committed = true;
  expect((await withOp(h, admin, sql, id)).status).toBe(200);
  expect(sends).toBe(1);
  await expectLimits(h, admin, null, 0);
});

it("送信前に中断した列変更は別操作を妨げず、版の変わった元の操作は送信しない", async () => {
  const h = new Harness();
  const { admin } = await standardSetup(h);
  const entry = h.log.entries.find(e => e.type === "execute" && e.sql === "CREATE WAREHOUSE wh");
  if (entry?.type !== "execute") throw new Error("missing admin session");
  const id = uuid7();
  const query = "ALTER TABLE sales.raw.orders ADD COLUMN late BIGINT";
  await expect(h.account.durableColumns(entry.session, query, id, stage => {
    if (stage === "admitted") throw new Error("stopped");
  })).rejects.toThrow("stopped");
  await h.ok(admin, "ALTER TABLE sales.raw.orders ADD COLUMN newer BIGINT");
  for (let i = 0; i < 2; i++) {
    expect(await errorCode(await withOp(h, admin, query, id))).toBe("CATALOG_VERSION_CHANGED");
  }
  expect(h.altered).toHaveLength(1);
});

const rewrite = "UPDATE sales.raw.orders SET id=id+1 WHERE id=1";

async function rewriteHarness(send = async () => '{"kind":"unknown"}') {
  let sends = 0;
  let inspections = 0;
  let onPrepare = async () => {};
  let onCheck = async () => {};
  const h = new Harness({ insert: {
    async insertStep(_, step) {
      switch (step.stage) {
        case "inspect":
          inspections++;
          return JSON.stringify({ table: step.table, namespace: step.namespace, table_uuid: "test",
            schema_id: 0, snapshot_id: "1", prefixes: ["test/data/op"], input: { request: step.request, plan: "{}" } });
        case "prepare": {
          await onPrepare();
          const marker = "shirokuma.op." + step.operation.replaceAll("-", "") + ".0";
          const snapshot = { "parent-snapshot-id": 1, "schema-id": 0, "snapshot-id": 2, "timestamp-ms": 1000,
            summary: { [marker]: "update", "added-files-size": "1" } };
          return JSON.stringify({ rows: "1", body: JSON.stringify({ updates: [{ snapshot }] }) });
        }
        case "check_ctas_mappings": await onCheck(); return "true";
        case "send": sends++; return send();
        default: throw new Error(step.stage);
      }
    },
    async reconcileData() { return '{"kind":"unknown"}'; },
  } });
  const { admin } = await standardSetup(h);
  const record = h.log.entries.find((entry) => entry.type === "execute" && entry.sql === "CREATE WAREHOUSE wh");
  if (record?.type !== "execute") throw new Error("missing admin session");
  const run = (id: string, stop?: string) => h.account.durableWrite(record.session, rewrite, id,
    (point) => { if (point === stop) throw new Error("stopped"); });
  const block = (point: string, fn: () => Promise<void>) => {
    if (point === "prepared") onPrepare = fn;
    else onCheck = fn;
  };
  return { h, admin, session: record.session, run, block, counts: () => [inspections, sends] };
}

it.each(["prepared", "claim"])("settles an unsent rewrite at %s, never resends a claimed write", async (point) => {
  const { h, run, block, counts } = await rewriteHarness();
  const owner = uuid7(), rejected = uuid7();
  block(point, async () => {
    block(point, async () => {});
    await expect(run(owner, "claimed")).rejects.toThrow("stopped");
  });
  const failed = { state: "FAILED", error: { code: "COMMIT_CONFLICT", sqlstate: "40001" } };
  expect(await run(rejected)).toMatchObject(failed);
  h.restartAccount();
  await expect(run(uuid7())).rejects.toMatchObject({ code: "OPERATION_OUTCOME_UNKNOWN", sqlstate: "40003" });
  expect(await run(rejected)).toMatchObject(failed);
  expect(await run(owner)).toMatchObject({ state: "UNKNOWN" });
  await expect(run(uuid7())).rejects.toMatchObject({ code: "OPERATION_OUTCOME_UNKNOWN", sqlstate: "40003" });
  expect(counts()).toEqual([2, 0]);
});

it("retries the admission probe after another sender finishes, without repeating its own send", async () => {
  let started!: () => void, release!: () => void;
  const ready = new Promise<void>(r => { started = r; });
  const gate = new Promise<void>(r => { release = r; });
  const { run, counts } = await rewriteHarness(async () => {
    started();
    await gate;
    return '{"kind":"invalidated","main":3}';
  });
  const a = run(uuid7());
  await ready;
  const id = uuid7();
  const b = run(id);
  expect(counts()).toEqual([1, 1]);
  release();
  expect((await a).state).toBe("FAILED");
  expect((await b).state).toBe("FAILED");
  expect((await run(id)).state).toBe("FAILED");
  expect(counts()).toEqual([2, 2]);
});

it("queues fresh rewrites by physical table before inspection and releases on failure", async () => {
  const { h, session } = await rewriteHarness();
  let release!: () => void;
  const hold = new Promise<void>(r => { release = r; });
  const order: string[] = [];
  const inspect = (label: string, sql: string) => h.account.withInsertLease(session, sql, uuid7(), async () => {
    order.push(label);
    if (label === "first") await hold;
    throw new Error("inspection stopped");
  }, async () => {}, undefined, undefined, undefined, undefined, undefined, undefined, () => {})
    .catch(e => expect(e.message).toBe("inspection stopped"));
  const first = inspect("first", rewrite);
  const second = inspect("second", "DELETE FROM SALES.RAW.ORDERS WHERE id=2");
  await inspect("other", "DELETE FROM sales.raw.regions WHERE region='EU'");
  expect(order).toEqual(["first", "other"]);
  release();
  await Promise.all([first, second]);
  expect(order).toEqual(["first", "other", "second"]);
});

it("expires a queued rewrite on time without opening a gap in the table queue", async () => {
  const { h, admin, session } = await rewriteHarness();
  await h.ok(admin, "ALTER SESSION SET STATEMENT_QUEUED_TIMEOUT_IN_SECONDS = 1");
  let release!: () => void;
  const hold = new Promise<void>(r => { release = r; });
  const order: string[] = [];
  const run = (label: string) => h.account.withInsertLease(session, rewrite, uuid7(), async () => {
    order.push(label);
    if (label === "first") await hold;
    throw new Error("stop");
  }, async () => {}, undefined, undefined, undefined, undefined, undefined, undefined, () => {});
  vi.useFakeTimers();
  try {
    const first = expect(run("first")).rejects.toThrow("stop");
    const second = expect(run("second")).rejects.toMatchObject({ code: "QUEUE_TIMEOUT" });
    await vi.advanceTimersByTimeAsync(1001);
    await second;
    const third = expect(run("third")).rejects.toThrow("stop");
    await vi.advanceTimersByTimeAsync(10);
    expect(order).toEqual(["first"]);
    release();
    await Promise.all([first, third]);
    expect(order).toEqual(["first", "third"]);
  } finally {
    release();
    vi.useRealTimers();
  }
});

it.each(["admitted", "leased", "child"])("persists a pre-send rejection on resuming %s", async (point) => {
  const { h, run, counts } = await rewriteHarness();
  const id = uuid7();
  await expect(run(id, point)).rejects.toThrow("stopped");
  await expect(run(uuid7(), "claimed")).rejects.toThrow("stopped");
  h.restartAccount();
  const error = { code: "COMMIT_CONFLICT", sqlstate: "40001" };
  if (point === "child") expect(await run(id)).toMatchObject({ state: "FAILED", error });
  else await expect(run(id)).rejects.toMatchObject(error);
  h.restartAccount();
  expect(await run(id)).toMatchObject({ state: "FAILED", error });
  expect(counts()).toEqual([2, 0]);
});

it("never sends again after transport loss even across a restart", async () => {
  const { h, run, counts } = await rewriteHarness(async () => { throw new Error("lost reply"); });
  const id = uuid7();
  expect(await run(id)).toMatchObject({ state: "UNKNOWN" });
  h.restartAccount();
  expect(await run(id)).toMatchObject({ state: "UNKNOWN" });
  expect(counts()).toEqual([1, 1]);
});

it("does not retry admission against an expired lease even with a live transport", async () => {
  let release!: () => void, started!: () => void;
  const hold = new Promise<void>(r => { release = r; });
  const sending = new Promise<void>(r => { started = r; });
  const { run, counts } = await rewriteHarness(async () => {
    started();
    await hold;
    return '{"kind":"unknown"}';
  });
  vi.useFakeTimers();
  const owner = run(uuid7());
  try {
    await sending;
    vi.setSystemTime(Date.now() + 3601000);
    await expect(run(uuid7())).rejects.toMatchObject({ code: "OPERATION_OUTCOME_UNKNOWN", sqlstate: "40003" });
    expect(counts()).toEqual([1, 1]);
  } finally {
    release();
    await owner;
    vi.useRealTimers();
  }
});

it.each(["ok", "stale", "transport", "QUERY_CANCELLED", "STATEMENT_TIMEOUT", "QUEUE_TIMEOUT"])(
  "speculative encoding %s respects cancellation and uses only the fresh inspection", async status => {
  const { h, session } = await rewriteHarness();
  let release!: () => void, started!: () => void;
  const hold = new Promise<void>(r => { release = r; });
  const preview = new Promise<void>(r => { started = r; });
  const events: string[] = [];
  const attempt = (label: string) => h.account.withInsertLease(session,
    label === "first" ? rewrite : rewrite.replace("WHERE id=1", "WHERE id=2"), uuid7(), async target => {
    events.push(label + ":inspect");
    return { table: target.table, namespace: target.namespace, table_uuid: "test",
      schema_id: 0, snapshot_id: label === "first" ? "1" : "2",
      prefixes: ["test/data/op"], input: { request: target.request!, plan: "{}" } };
  }, async work => {
    if (work.kind !== "prepare_insert") throw new Error("missing lease");
    events.push(label + ":lease:" + work.pin.snapshot_id);
    if (label === "first") await hold;
  }, undefined, undefined, undefined, undefined, undefined, undefined, () => {}, async () => {
    events.push(label + ":memory");
    started();
    if (status === "transport") throw new Error("preview offline");
    if (status !== "ok") throw new CoreFailure({code: status === "stale" ? "INVALID_ARGUMENT" : status,
      message: "preview failed", status: 400, sqlstate: "57014"});
  });
  const first = attempt("first");
  await Promise.resolve();
  const second = attempt("second");
  await preview;
  expect(events).toEqual(["first:inspect", "first:lease:1", "second:memory"]);
  release();
  if (["QUERY_CANCELLED", "STATEMENT_TIMEOUT", "QUEUE_TIMEOUT"].includes(status)) {
    await expect(second).rejects.toMatchObject({ code: status });
    await first;
    expect(events.at(-1)).toBe("second:memory");
    return;
  }
  await Promise.all([first, second]);
  expect(events.slice(-2)).toEqual(["second:inspect", "second:lease:2"]);
});

it("skips redundant speculative encoding on identical predicates", async () => {
  const { h, session } = await rewriteHarness();
  let release!: () => void, entered!: () => void;
  const hold = new Promise<void>(r => { release = r; });
  const ready = new Promise<void>(r => { entered = r; });
  let previews = 0, leases = 0;
  const run = (sql: string) => h.account.withInsertLease(session, sql, uuid7(), async target => ({
    table: target.table, namespace: target.namespace, table_uuid: "test",
    schema_id: 0, snapshot_id: "1", prefixes: ["test/data/op"], input: { request: target.request!, plan: "{}" },
  }), async work => {
    if (work.kind !== "prepare_insert") throw new Error("missing lease");
    if (++leases === 1) { entered(); await hold; }
  }, undefined, undefined, undefined, undefined, undefined, undefined, () => {}, async () => { previews++; });
  const first = run(rewrite);
  await ready;
  const second = run(rewrite.replace("id+1", "id+2"));
  await Promise.resolve();
  release();
  await Promise.all([first, second]);
  expect([previews, leases]).toEqual([0, 2]);
});
