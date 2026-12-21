import { expect, it } from "vitest";
import { cloneHttp, type CloneTransport } from "../src/account/clone";
import { Readers } from "../src/account/gc";
import { uuid7 } from "../src/core/wasm";
import { Harness, standardSetup, errorCode } from "./harness";

function operation(h: Harness, token: string, sql: string, operation_id: string) {
  return h.app.request("/v1/sql", {
    method: "POST",
    headers: { authorization: "Bearer " + token },
    body: JSON.stringify({ sql, operation_id }),
  });
}
async function rows(h: Harness, token: string, sql: string) {
  return ((await (await h.ok(token, sql)).json()) as { rows: unknown[][] }).rows;
}
function catalog() {
  let inspect = false;
  const registrations: string[] = [];
  const transport: CloneTransport = async (step) => {
    if (step.stage === "plan") {
      const uuid = uuid7();
      return {
        plan: {
          uuid,
          root: "s3://warehouse/ns/" + uuid,
          metadata: "opaque",
          source_uuid: uuid7(),
          snapshot: "9007199254740993",
          schema_id: 0,
        },
      };
    }
    if (step.stage === "register") {
      registrations.push(step.table.target);
      throw Error("lost registration reply");
    }
    return { confirmed: inspect };
  };
  return {
    transport,
    registrations,
    confirm() {
      inspect = true;
    },
  };
}

it("keeps a hierarchy invisible and GC fenced until recovery proves every child once", async () => {
  const h = new Harness();
  const { admin } = await standardSetup(h);
  const c = catalog();
  h.account["physical"].clone = c.transport;
  const op = uuid7();
  const sql = "CREATE SCHEMA sales.copy CLONE sales.raw";
  expect(await errorCode(await operation(h, admin, sql, op))).toBe("OPERATION_OUTCOME_UNKNOWN");
  expect(c.registrations).toHaveLength(1);
  h.restartAccount();
  h.account["physical"].clone = c.transport;
  h.account.enableCollection(new Readers((q, ...args) => h.db.prepare(q).all(...args)));
  expect(
    await h.account.collect(async () => {
      throw Error("unexpected collection");
    }),
  ).toEqual({ busy: true });
  expect(await rows(h, admin, "SHOW SCHEMAS LIKE 'COPY' IN DATABASE SALES")).toEqual([]);
  expect((await rows(h, admin, "SHOW OPERATIONS ID = '" + op + "'"))[0]?.[2]).toBe("UNKNOWN");
  c.confirm();
  expect((await rows(h, admin, "ALTER OPERATION '" + op + "' RECONCILE"))[0]?.[1]).toBe("COMMITTED");
  h.restartAccount();
  expect((await operation(h, admin, sql, op)).status).toBe(200);
  expect(new Set(c.registrations).size).toBe(2);
  expect(c.registrations).toHaveLength(2);
  expect(await rows(h, admin, "SHOW TABLES IN SCHEMA sales.copy")).toHaveLength(2);
});

it("checks original role at publication after restart and leaves an orphan for GC after revocation", async () => {
  const h = new Harness();
  const { admin, alice } = await standardSetup(h);
  await h.ok(admin, "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst");
  const c = catalog();
  h.account["physical"].clone = c.transport;
  const op = uuid7();
  const sql = "CREATE TABLE sales.raw.copy CLONE sales.raw.orders";
  expect(await errorCode(await operation(h, alice, sql, op))).toBe("OPERATION_OUTCOME_UNKNOWN");
  await h.ok(admin, "REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE analyst");
  h.restartAccount();
  c.confirm();
  h.account["physical"].clone = c.transport;
  expect((await rows(h, admin, "ALTER OPERATION '" + op + "' RECONCILE"))[0]?.[1]).toBe("ENDED_UNPUBLISHED");
  expect(await rows(h, alice, "SHOW TABLES LIKE 'COPY' IN SCHEMA sales.raw")).toEqual([]);
  expect(c.registrations).toHaveLength(1);
  h.account.enableCollection(new Readers((q, ...args) => h.db.prepare(q).all(...args)));
  await h.account.collect(async ({ inventory }) => {
    expect(inventory).toMatchObject({
      targets: expect.arrayContaining([expect.objectContaining({ table: c.registrations[0], retired: true })]),
    });
    return { roots: [], deleted: 0, unregistered: 0, expired: 0, deferred: 0, storage_bytes: "0" };
  });
});

it("removes inherited policy dependencies exactly at the dropped parent's deadline without a sweep", async () => {
  let now = Date.now();
  const h = new Harness({ clock: () => now });
  const { admin } = await standardSetup(h);
  const c = catalog();
  c.confirm();
  h.account["physical"].clone = c.transport;
  await h.all(
    admin,
    `CREATE MASKING POLICY mp AS (v VARCHAR) RETURNS VARCHAR -> 'masked';
 ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY mp;
 CREATE SCHEMA sales.archive CLONE sales.raw;
 ALTER TABLE sales.raw.orders MODIFY COLUMN email UNSET MASKING POLICY;
 DROP SCHEMA sales.archive`,
  );
  const refs = "SHOW POLICY REFERENCES FOR POLICY sales.raw.mp";
  expect((await rows(h, admin, refs))[0]?.[8]).toBeTruthy();
  now += 86400000 - 1;
  expect(await errorCode(await h.sql(admin, "DROP MASKING POLICY sales.raw.mp"))).toBe("OBJECT_HAS_DEPENDENTS");
  now += 1;
  expect(await rows(h, admin, refs)).toEqual([]);
  await h.ok(admin, "DROP MASKING POLICY sales.raw.mp");
  expect(await errorCode(await h.sql(admin, "UNDROP SCHEMA sales.archive"))).toBe("OBJECT_NOT_FOUND");
});

it("aborts a planner that stopped before any registration and fences the stale reply", async () => {
  const h = new Harness();
  const { admin } = await standardSetup(h);
  const op = uuid7();
  const sql = "CREATE TABLE sales.raw.dest CLONE sales.raw.orders";
  const c = catalog();
  let notify!: () => void;
  let release!: () => void;
  const started = new Promise<void>((resolve) => {
    notify = resolve;
  });
  const wait = new Promise<void>((resolve) => {
    release = resolve;
  });
  h.account["physical"].clone = async (step) => {
    notify();
    await wait;
    return c.transport(step);
  };
  const pending = operation(h, admin, sql, op);
  await started;
  h.restartAccount();
  try {
    expect((await rows(h, admin, "ALTER OPERATION '" + op + "' RECONCILE"))[0]?.[1]).toBe("FAILED");
  } finally {
    release();
  }
  expect((await pending).ok).toBe(false);
  expect(c.registrations).toHaveLength(0);
  expect(await rows(h, admin, "SHOW TABLES LIKE 'DEST' IN SCHEMA sales.raw")).toEqual([]);
});

it("never exposes a partial database when the second register is rejected", async () => {
  const h = new Harness();
  const { admin } = await standardSetup(h);
  const c = catalog();
  c.confirm();
  h.account["physical"].clone = async (step) =>
    step.stage === "register" && c.registrations.length === 1 ? { rejected: true } : c.transport(step);
  const op = uuid7();
  expect(await errorCode(await operation(h, admin, "CREATE DATABASE dup CLONE sales", op))).toBe(
    "CATALOG_VERSION_CHANGED",
  );
  h.restartAccount();
  expect((await rows(h, admin, "SHOW OPERATIONS ID = '" + op + "'"))[0]?.[2]).toBe("ENDED_UNPUBLISHED");
  expect(await rows(h, admin, "SHOW DATABASES LIKE 'DUP'")).toEqual([]);
});

it("restores the last drop in journal order within one clock tick", async () => {
  const now = Date.now();
  const h = new Harness({ clock: () => now });
  const { admin } = await standardSetup(h);
  await h.all(admin, `DROP TABLE orders; CREATE TABLE orders (newest BIGINT); DROP TABLE orders; UNDROP TABLE orders`);
  expect((await rows(h, admin, "DESCRIBE TABLE orders")).map((r) => r[0])).toEqual(["NEWEST"]);
});

it("sends CLONE only through the selected private maintenance transport", async () => {
  const token = "a".repeat(32);
  const table = { namespace: "src", table: "t", target_namespace: "dst", target: "t", evidence: "proof" };
  const step = { stage: "plan", table } as const;
  const send: typeof fetch = async (url, init) => {
    expect(String(url)).toBe("http://127.0.0.1:18775/gc");
    expect(init?.redirect).toBe("manual");
    expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
    expect(JSON.parse(String(init?.body))).toEqual({ stage: "clone", step });
    return Response.json({ confirmed: true });
  };
  expect(await cloneHttp("http://127.0.0.1:18775", token, send)(step)).toEqual({ confirmed: true });
  expect(() => cloneHttp("http://example.org", token, send)).toThrow("Invalid catalog endpoint");
});
