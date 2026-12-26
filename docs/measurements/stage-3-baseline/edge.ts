import { expect, it, vi, afterEach } from "vitest";
import { Readers } from "../src/account/gc";
import { uuid7, random128 } from "../src/core/wasm";
import { Harness, standardSetup } from "./harness";

const stage = {
  STAGE_ENDPOINT: "https://storage.test",
  STAGE_BUCKET: "demo",
  STAGE_ACCESS_KEY_ID: "internal",
  STAGE_SECRET_ACCESS_KEY: "local-test",
  STAGE_ENCRYPTION_KEY: "2a".repeat(32),
};
afterEach(() => vi.unstubAllGlobals());
const empty = { storage_bytes: "0", expired: 0, deleted: 0, unregistered: 0, deferred: 0, roots: [] };
async function gc(h: Harness) {
  h.account.enableCollection(new Readers((q, ...a) => h.db.prepare(q).all(...a)));
  return h.account.collect(async () => empty);
}
it.each(["control", "insert", "ctas", "export", "oldCreate", "oldColumn"])("recovery %s", async (kind) => {
  let now = Date.now();
  const h = new Harness({
    clock: () => now,
    stage,
    insert: {
      insertStep: async (_, r) => {
        if (r.stage !== "plan_ctas") throw Error("unexpected step");
        return JSON.stringify({
          request: r.request,
          plan: "fixture",
          columns: [{ name: "ID", logical_type: "BIGINT", nullable: true }],
        });
      },
      reconcileData: async () => {
        throw Error("no send");
      },
    },
  });
  const { admin } = await standardSetup(h);
  if (kind === "control") {
    expect(await gc(h)).toEqual(empty);
    return;
  }
  await h.ok(admin, "CREATE STAGE ST");
  const entry = h.log.entries.find((e) => e.type === "execute" && e.sql === "CREATE WAREHOUSE wh");
  if (entry?.type !== "execute") throw Error("missing session");
  const session = entry.session;
  const operation = uuid7(now);
  if (kind === "insert") {
    await h.account.withInsertLease(
      session,
      "INSERT INTO sales.raw.orders (id) VALUES (1)",
      operation,
      async (target) => ({
        ...target,
        table_uuid: uuid7(),
        schema_id: 0,
        snapshot_id: null,
        prefixes: ["test/data/op"],
      }),
      async (work) => {
        expect(work.kind).toBe("prepare_insert");
      },
    );
  } else if (kind === "ctas") {
    expect((await h.account.admitCtas(session, "CREATE TABLE new_t AS SELECT 1 AS id", operation)).kind).toBe(
      "ctas_reserved",
    );
  } else if (kind === "export") {
    expect(
      h.account["apply"]({
        type: "prepare_export",
        session,
        operation,
        sql: "COPY INTO @ST/out FROM orders",
        now,
      }),
    ).toMatchObject({ kind: "export_state" });
  } else {
    const sql =
      kind === "oldCreate" ? "CREATE TABLE t_old (id BIGINT)" : "ALTER TABLE orders ADD COLUMN flag BIGINT";
    expect(
      h.account["apply"]({ type: "execute", session, operation, sql, seed: random128(), now }),
    ).toMatchObject({ kind: kind === "oldCreate" ? "create_table" : "alter_columns" });
  }
  for (let i = 0; i < 2; i++) {
    now += 60000;
    h.restartAccount();
    const res = await h.sql(admin, "ALTER OPERATION '" + operation + "' RECONCILE");
    const body = await res.json() as { rows?: unknown[][]; code?: string };
    console.log(
      kind,
      i + 1,
      res.status,
      JSON.stringify(body.rows?.map((r) => r.slice(1, 5)) ?? body.code),
      await gc(h),
    );
  }
});

it("idle pipe", async () => {
  let now = Date.now(),
    lists = 0,
    inspect = 0;
  vi.stubGlobal("fetch", async () => {
    lists++;
    return new Response("<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>");
  });
  const h = new Harness({
    stage,
    clock: () => now,
    insert: {
      insertStep: async (_, r) => {
        if (r.stage !== "inspect") throw Error("unexpected step");
        inspect++;
        return JSON.stringify({
          namespace: r.namespace,
          table: r.table,
          table_uuid: "00000000-0000-0000-0000-000000000117",
          schema_id: 0,
          snapshot_id: null,
          prefixes: ["warehouse/data/pipe-audit"],
          input: { request: r.request, plan: "{}" },
        });
      },
      reconcileData: async () => {
        throw Error("no send");
      },
    },
  });
  const { admin } = await standardSetup(h);
  await h.all(
    admin,
    "CREATE TABLE dst (id NUMBER, email VARCHAR); CREATE STAGE ST; CREATE PIPE p AUTO_INGEST=TRUE AS COPY INTO dst FROM @ST/in/",
  );
  const start = h.log.head();
  for (let i = 1; i <= 1500; i++) {
    now += 60000;
    await h.account.taskTick();
    if (i === 5 || i === 1500 || h.log.head() === 3000 || h.log.head() === 3001)
      console.log({ i, start, inspect, lists, head: h.log.head() });
  }
  console.log({
    inspect,
    lists,
    delta: h.log.head() - start,
    entries: h.log.entries.slice(start, start + 10).map((e) => e.type),
  });
  h.restartAccount();
  expect((await h.sql(admin, "SHOW PIPES")).status).toBe(200);
}, 120000);
it("physical clone without management transport", async () => {
  const h = new Harness();
  const { admin } = await standardSetup(h);
  const res = await h.sql(admin, "CREATE TABLE dst CLONE orders");
  console.log(res.status, (await res.json() as {code?: string}).code);
});

it.each(["control", "SCHEMA sales.dup CLONE sales.raw", "DATABASE dup CLONE sales"])(
  "schedule state %s",
  async (sql) => {
    const h = new Harness({ stage });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      "CREATE TABLE dst (id NUMBER); CREATE STAGE ST; CREATE PIPE p AUTO_INGEST=TRUE AS COPY INTO dst FROM @ST/in/; CREATE TASK t WAREHOUSE = wh SCHEDULE = '1 MINUTE' AS INSERT INTO dst VALUES (1); ALTER TASK t RESUME",
    );
    h.account["physical"].clone = async (step) => {
      if (step.stage !== "plan") return { confirmed: true };
      const uuid = uuid7();
      return {
        plan: {
          uuid,
          root: "s3://warehouse/ns/" + uuid,
          metadata: "opaque",
          source_uuid: uuid7(),
          snapshot: "10",
          schema_id: 0,
        },
      };
    };
    if (sql !== "control") {
      await h.ok(admin, "CREATE " + sql);
      await h.ok(admin, "USE SCHEMA " + (sql.startsWith("SCHEMA") ? "sales.dup" : "dup.raw"));
    }

    const now = Date.now() + 65000;
    h.account["apply"]({ type: "task_tick", now });
    h.account["apply"]({ type: "pipe_tick", now });
    for (const op of ["task_pending", "pipe_pending"] as const) {
      console.log(op, (h.account["state"]().call({ op }) as {runs: string[]}).runs.length);
    }
    const pipes = await (await h.ok(admin, "SHOW PIPES")).json() as { rows: unknown[][] };
    console.log(
      "database/schema/paused",
      pipes.rows.map((row) => [row[2], row[3], row[7]]),
    );
  },
);
it("login choices", async () => {
  const h = new Harness();
  const res = await h.app.request("/login");
  expect(res.status).toBe(200);
  const html = await res.text();
  console.log(
    "inputs",
    Array.from(html.matchAll(/<input[^>]+type="([^"]+)"/g), (m) => m[1]),
    "buttons",
    Array.from(html.matchAll(/<button[^>]*>([^<]+)</g), (m) => m[1]),
  );
});
