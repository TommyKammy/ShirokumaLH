// 読み取り実行制御（通常SQLと内部のバインド済み読み取りで共通）の回帰試験。
import { describe, expect, it, vi } from "vitest";
import { Readers } from "../src/account/gc";
import { sessionKey } from "../src/auth/token";
import { uuid7 } from "../src/core/wasm";
import type { GateResult, WarehouseGate } from "../src/warehouse/gate";
import { Harness, deferred, standardSetup } from "./harness";

const SELECT = "SELECT * FROM orders";
const empty = { storage_bytes: "0", expired: 0, deleted: 0, unregistered: 0, deferred: 0, roots: [] };

function enable(h: Harness) {
  h.account.enableCollection(new Readers((sql, ...args) => h.db.prepare(sql).all(...args)));
}

async function until(condition: () => boolean, label: string): Promise<void> {
  const limit = Date.now() + 2_000;
  while (!condition()) {
    if (Date.now() >= limit) throw new Error(`timed out waiting for ${label}`);
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

type Mode = {
  name: string;
  run: (gate: WarehouseGate, session: string, sql: string, deadlineMs?: number) => Promise<GateResult>;
};

const modes: Mode[] = [
  {
    name: "通常SQL",
    run: (gate, session, sql, deadlineMs) =>
      gate.submit(session, sql, false, ["read"], undefined, undefined, undefined, deadlineMs),
  },
  {
    name: "バインド",
    run: (gate, session, sql, deadlineMs) =>
      gate.executeBoundQuery(session, sql, uuid7(), {
        allowed: ["read"],
        ...(deadlineMs === undefined ? {} : { deadlineMs }),
      }),
  },
];

describe.each(modes)("読み取り実行制御（$name）", (mode) => {
  it("起動に失敗しても実行枠が戻り、次の文を実行できる", async () => {
    const h = new Harness({ gate: { maxConcurrent: 1 } });
    const { admin } = await standardSetup(h);
    await h.ok(admin, "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 1");
    const session = await sessionKey(admin);
    const engine = h.engine("WH");
    const gate = h.gate("WH");
    const before = engine.received.length;
    engine.failStart = Error("start failed");
    await expect(mode.run(gate, session, SELECT)).rejects.toThrow();
    expect(engine.received).toHaveLength(before);
    engine.failStart = undefined;
    const result = await mode.run(gate, session, SELECT, Date.now() + 1000);
    expect(result.kind).toBe("engine");
    if (result.kind === "engine") await result.response.arrayBuffer();
    expect(engine.received).toHaveLength(before + 1);
  });

  it("実行枠の待機を中断しても枠が戻り、次の文を実行できる", async () => {
    const h = new Harness({ gate: { maxConcurrent: 1 } });
    const { admin } = await standardSetup(h);
    await h.ok(admin, "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 1");
    const session = await sessionKey(admin);
    const engine = h.engine("WH");
    const gate = h.gate("WH");
    const before = engine.received.length;
    const hold = deferred();
    engine.execHold = hold.promise;
    const first = mode.run(gate, session, SELECT);
    await until(() => engine.received.length === before + 1, "first statement");
    const waiting = mode.run(gate, session, SELECT);
    const slots = (gate as unknown as { slots: { waiters: unknown[] } }).slots;
    await until(() => slots.waiters.length === 1, "queued statement");
    const waitingRejected = expect(waiting).rejects.toMatchObject({ code: "QUERY_CANCELLED" });
    await gate.abortAll();
    await waitingRejected;
    const firstResult = await first;
    expect(firstResult.kind).toBe("engine");
    if (firstResult.kind === "engine") {
      expect(firstResult.response.status).toBe(499);
      await firstResult.response.arrayBuffer();
    }
    engine.execHold = undefined;
    hold.resolve();
    const next = await mode.run(gate, session, SELECT, Date.now() + 1000);
    expect(next.kind).toBe("engine");
    if (next.kind === "engine") await next.response.arrayBuffer();
    expect(engine.received).toHaveLength(before + 2);
  });

  it("本文を保持中でも枠は解放され、次の文の応答を得られる", async () => {
    const h = new Harness({ gate: { maxConcurrent: 1 } });
    const { admin } = await standardSetup(h);
    await h.ok(admin, "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 1");
    const session = await sessionKey(admin);
    const engine = h.engine("WH");
    const gate = h.gate("WH");
    const before = engine.received.length;
    const hold = deferred();
    engine.bodyHold = hold.promise;
    let first: GateResult | undefined;
    let second: GateResult | undefined;
    try {
      first = await mode.run(gate, session, SELECT);
      expect(first.kind).toBe("engine");
      if (first.kind !== "engine") throw new Error("expected an engine response");
      expect(first.response.status).toBe(200);
      // 先行クエリの本文は保持したまま、応答時に解放された枠で次の文を実行する。
      engine.bodyHold = undefined;
      second = await mode.run(gate, session, SELECT, Date.now() + 1000);
      expect(second.kind).toBe("engine");
      if (second.kind !== "engine") throw new Error("expected an engine response");
      expect(second.response.status).toBe(200);
      expect((await second.response.arrayBuffer()).byteLength).toBeGreaterThan(0);
      expect(engine.received).toHaveLength(before + 2);
    } finally {
      engine.bodyHold = undefined;
      hold.resolve();
      for (const result of [first, second]) {
        if (result?.kind === "engine" && !result.response.bodyUsed) {
          await result.response.arrayBuffer();
        }
      }
    }
  });

  it("本文転送中はインスタンスを保持し、解放失敗でも応答を維持して終了後に止める", async () => {
    const h = new Harness({ reconcile: true });
    const { admin } = await standardSetup(h);
    const session = await sessionKey(admin);
    enable(h);
    let failRelease = true;
    Object.assign(h.link("WH"), {
      readLease: async (id: string, active: boolean, owner?: string) => {
        if (!active && failRelease) throw Error("release RPC unavailable");
        h.account.readLease(id, active, owner);
      },
      pendingReads: async (owner: string) => h.account.pendingReads(owner),
    });
    const engine = h.engine("WH");
    const gate = h.gate("WH");
    const owner = JSON.stringify([gate.warehouse, "XSMALL"]);
    const hold = deferred();
    engine.bodyHold = hold.promise;
    const result = await mode.run(gate, session, SELECT);
    expect(result.kind).toBe("engine");
    if (result.kind !== "engine") throw new Error("expected an engine response");
    expect(result.response.status).toBe(200);
    expect(h.account.pendingReads(owner)).toHaveLength(1);
    expect(await h.account.collect(async () => empty)).toEqual({ busy: true });
    failRelease = false;
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    expect(engine.runningSizes.has("XSMALL")).toBe(true);
    hold.resolve();
    expect((await result.response.arrayBuffer()).byteLength).toBeGreaterThan(0);
    await vi.waitFor(() => expect(engine.runningSizes.has("XSMALL")).toBe(false));
    expect(engine.stoppedSizes).toContain("XSMALL");
    expect(await h.account.collect(async () => empty)).toEqual(empty);
  });

  it("送信後に応答を失ったときは読み取りリースが残り、停止で解放される", async () => {
    const h = new Harness({ reconcile: true });
    const { admin } = await standardSetup(h);
    const session = await sessionKey(admin);
    enable(h);
    Object.assign(h.link("WH"), {
      readLease: async (id: string, active: boolean, owner?: string) => h.account.readLease(id, active, owner),
      pendingReads: async (owner: string) => h.account.pendingReads(owner),
    });
    const engine = h.engine("WH");
    const gate = h.gate("WH");
    const execute = engine.execute;
    engine.execute = async () => { throw Error("lost engine response"); };
    await expect(mode.run(gate, session, SELECT, Date.now() + 1000)).rejects.toThrow();
    engine.execute = execute;
    const owner = JSON.stringify([gate.warehouse, "XSMALL"]);
    expect(h.account.pendingReads(owner)).toHaveLength(1);
    expect(await h.account.collect(async () => empty)).toEqual({ busy: true });
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    await vi.waitFor(() => expect(h.account.pendingReads(owner)).toHaveLength(0));
    expect(await h.account.collect(async () => empty)).toEqual(empty);
  });
});

it("separates time in the warehouse queue from the engine round trip", async () => {
  const h = new Harness({ gate: { maxConcurrent: 1 } });
  const { admin } = await standardSetup(h);
  await h.ok(admin, "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 1");
  const session = await sessionKey(admin);
  const engine = h.engine("WH");
  const gate = h.gate("WH");
  const hold = deferred();
  engine.execHold = hold.promise;
  const before = engine.received.length;
  let clock = 100;
  const now = vi.spyOn(performance, "now").mockImplementation(() => clock);
  try {
    const first = gate.submit(session, SELECT, false, ["read"]);
    await until(() => engine.received.length === before + 1, "first request");
    const next = gate.submit(session, SELECT, false, ["read"]);
    const slots = (gate as unknown as { slots: { waiters: unknown[] } }).slots;
    await until(() => slots.waiters.length === 1, "waiting for slot");
    clock += 37;
    hold.resolve();
    const results = await Promise.all([first, next]);
    for (const result of results) {
      if (result.kind !== "engine") throw new Error("missing engine result");
      await result.response.arrayBuffer();
    }
    expect(results[0]).toMatchObject({ timing: { source: "engine", queue_ms: 0, engine_wait_ms: 37 } });
    expect(results[1]).toMatchObject({ timing: { source: "engine", queue_ms: 37, engine_wait_ms: 0 } });
  } finally {
    hold.resolve();
    now.mockRestore();
  }
});
