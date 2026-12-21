import { uuid7 } from "../src/core/wasm";
import { expect, it, vi } from "vitest";
import { Readers, type Inventory, type Transport } from "../src/account/gc";
import { Harness, standardSetup } from "./harness";

const empty = { storage_bytes: "0", expired: 0, deleted: 0, unregistered: 0, deferred: 0, roots: [] };
function enable(h: Harness) {
  h.account.enableCollection(new Readers((sql, ...args) => h.db.prepare(sql).all(...args)));
}

it("GC protects live, retained and inherited tables and resumes after a lost sweep reply", async () => {
  let now = Date.now();
  const h = new Harness({ clock: () => now });
  const { admin } = await standardSetup(h);
  enable(h);
  await h.ok(admin, "ALTER SCHEMA sales.raw SET DATA_RETENTION_TIME_IN_DAYS = 2");
  await h.ok(admin, "DROP TABLE sales.raw.orders");
  const roots = ["s3://warehouse/test/root"];
  const snapshots: Inventory[] = [];
  const send: Transport = async (request) => {
    snapshots.push(request.inventory);
    if (request.stage === "sweep") throw Error("lost reply");
    return { roots };
  };
  h.account.readLease("reader", true);
  h.restartAccount();
  enable(h);
  expect(await h.account.collect(send)).toEqual({ busy: true });
  expect(snapshots).toHaveLength(0);
  h.account.readLease("reader", false);
  await expect(h.account.collect(send)).rejects.toThrow("lost reply");
  expect(snapshots[0]).toMatchObject({
    targets: expect.arrayContaining([
      expect.objectContaining({ retired: false, cutoff_ms: null }),
      expect.objectContaining({ retired: false, cutoff_ms: now - 2 * 86400000 }),
    ]),
  });
  h.restartAccount();
  enable(h);
  expect(() => h.account.readLease("late", true)).toThrow();
  expect((await h.sql(admin, "DROP TABLE sales.raw.regions")).status).toBe(409);
  await h.account.collect(async ({ inventory }) => {
    expect(inventory).toMatchObject({ locked: true, roots });
    return empty;
  });
  now += 2 * 86400000;
  await h.account.collect(async ({ inventory }) => {
    expect(inventory).toMatchObject({
      locked: false,
      targets: expect.arrayContaining([
        expect.objectContaining({ retired: true }),
        expect.objectContaining({ retired: false, cutoff_ms: now - 2 * 86400000 }),
      ]),
    });
    return empty;
  });
  await h.ok(admin, "DROP TABLE sales.raw.regions");
});

it("an intervening publication or read prevents the sweep", async () => {
  const h = new Harness();
  const { admin } = await standardSetup(h);
  enable(h);
  await expect(
    h.account.collect(async ({ stage }) => {
      expect(stage).toBe("plan");
      await h.ok(admin, "CREATE TABLE new_table (n BIGINT)");
      return empty;
    }),
  ).rejects.toMatchObject({ code: "CATALOG_VERSION_CHANGED" });
  expect(
    await h.account.collect(async ({ stage }) => {
      expect(stage).toBe("plan");
      h.account.readLease("late", true);
      return empty;
    }),
  ).toEqual({ busy: true });
  h.account.readLease("late", false);
  expect(await h.account.collect(async () => empty)).toEqual(empty);
});

it("does not collect an unresolved CREATE even after its lease would have expired", async () => {
  let now = Date.now();
  const h = new Harness({ clock: () => now });
  const { admin } = await standardSetup(h);
  h.account["physical"].create = async () => {
    throw Error("missing receipt");
  };
  const response = await h.app.request("/v1/sql", {
    method: "POST",
    headers: { authorization: `Bearer ${admin}` },
    body: JSON.stringify({ sql: "CREATE TABLE sales.raw.uncertain (id BIGINT)", operation_id: uuid7(now) }),
  });
  expect(await response.json()).toMatchObject({ code: "OPERATION_OUTCOME_UNKNOWN" });
  now += 90 * 86400000;
  h.restartAccount();
  enable(h);
  expect(
    await h.account.collect(async () => {
      throw Error("no scan allowed");
    }),
  ).toEqual({ busy: true });
});

it("retains ownership of the losing CREATE across restart without retiring the winning table", async () => {
  const h = new Harness();
  const { admin } = await standardSetup(h);
  const physical = h.account["physical"];
  const create = physical.create.bind(physical);
  let abandoned = "";
  const statement = "CREATE TABLE sales.raw.race (id BIGINT)";
  physical.create = async (warehouse, pending) => {
    const version = await create(warehouse, pending);
    abandoned = pending.physical;
    physical.create = create;
    await h.ok(admin, statement);
    return version;
  };
  expect((await h.sql(admin, statement)).status).toBe(409);
  h.restartAccount();
  enable(h);
  const result = await h.account.collect(async ({ inventory }) => {
    if ("busy" in inventory) throw Error("resolved create should be eligible");
    const targets = inventory.targets as { retired: boolean; table: string }[];
    expect(targets).toHaveLength(4);
    expect(targets.filter((t) => t.retired).map((t) => t.table)).toEqual([abandoned]);
    return empty;
  });
  expect(result).toEqual(empty);
});

it("a lost engine response stays protected across eviction until that engine stops", async () => {
  const h = new Harness();
  const { admin } = await standardSetup(h);
  enable(h);
  Object.assign(h.link("WH"), {
    readLease: async (id: string, active: boolean, owner?: string) => h.account.readLease(id, active, owner),
    pendingReads: async (owner: string) => h.account.pendingReads(owner),
  });
  const engine = h.engine("WH");
  const execute = engine.execute;
  engine.execute = async () => { throw Error("lost engine response"); };
  expect((await h.sql(admin, "SELECT * FROM orders")).status).toBe(500);
  engine.execute = execute;
  h.evict("WH");
  h.restartAccount();
  enable(h);
  await h.ok(admin, "SELECT * FROM orders");
  const owner = JSON.stringify([h.gate("WH").warehouse, "XSMALL"]);
  expect(h.account.pendingReads(owner)).toHaveLength(1);
  const sweep = () => h.account.collect(async () => empty);
  expect(await sweep()).toEqual({ busy: true });
  h.account.readLease("other", true, JSON.stringify(["another", "XSMALL"]));
  engine.failStop = Error("stop failed");
  await h.sql(admin, "ALTER WAREHOUSE WH SUSPEND");
  expect(h.account.pendingReads(owner)).toHaveLength(1);
  engine.failStop = undefined;
  const stop = engine.stop.bind(engine);
  engine.stop = async (size) => {
    await stop(size);
    // A late stop acknowledgement must not remove a new generation's reader.
    if (size === "XSMALL") h.account.readLease("late", true, owner);
  };
  await h.gate("WH").alarm();
  expect(h.account.pendingReads(owner)).toEqual(["late"]);
  h.account.readLease("late", false);
  expect(await sweep()).toEqual({ busy: true });
  h.account.readLease("other", false);
  expect(await sweep()).toEqual(empty);
});

it("migrating readers without ownership preserves their protection", async () => {
  const h = new Harness();
  await standardSetup(h);
  h.db.prepare("CREATE TABLE gc_readers (query_id TEXT PRIMARY KEY)").run();
  h.db.prepare("INSERT INTO gc_readers VALUES ('legacy')").run();
  enable(h);
  expect(h.account.pendingReads("new")).toEqual([]);
  expect(await h.account.collect(async () => empty)).toEqual({ busy: true });
  h.account.readLease("legacy", false);
  expect(await h.account.collect(async () => empty)).toEqual(empty);
});

it("a failed lease release preserves the response and allows retirement after the body drains", async () => {
  const h = new Harness({ reconcile: true });
  const { admin } = await standardSetup(h);
  enable(h);
  let failRelease = true;
  Object.assign(h.link("WH"), {
    readLease: async (id: string, active: boolean, owner?: string) => {
      if (!active && failRelease) throw Error("release RPC unavailable");
      h.account.readLease(id, active, owner);
    },
    pendingReads: async (owner: string) => h.account.pendingReads(owner),
  });
  const response = await h.ok(admin, "SELECT * FROM orders");
  expect(await h.account.collect(async () => empty)).toEqual({ busy: true });
  failRelease = false;
  await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
  const engine = h.engine("WH");
  expect(engine.runningSizes.has("XSMALL")).toBe(true);
  expect((await response.arrayBuffer()).byteLength).toBeGreaterThan(0);
  await vi.waitFor(() => expect(engine.stoppedSizes).toContain("XSMALL"));
  await vi.waitFor(async () => expect(await h.account.collect(async () => empty)).toEqual(empty));
});
