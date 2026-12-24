import { describe, expect, it } from "vitest";
import { sessionKey } from "../src/auth/token";
import type { QueryTargets } from "../src/core/types";
import { CoreFailure } from "../src/core/wasm";
import { type StatementDeps, queryControl } from "../src/statement";
import type { Outcome } from "../src/wire";
import { Harness, errorCode, standardSetup } from "./harness";

const USER = "1".repeat(32);
const WH_A = "a".repeat(32);
const WH_B = "b".repeat(32);
const Q1 = "11111111-1111-4111-8111-111111111111";
const Q2 = "22222222-2222-4222-8222-222222222222";
const Q3 = "33333333-3333-4333-8333-333333333333";
const Q4 = "44444444-4444-4444-8444-444444444444";

function makeDeps(
  targets: QueryTargets,
  activeQueries: NonNullable<StatementDeps["activeQueries"]>,
  onTargets?: (session: string, actor: unknown, cancel?: string) => void,
): StatementDeps {
  return {
    core: {} as StatementDeps["core"],
    account: {
      queryTargets: async (session, actor, cancel): Promise<Outcome<QueryTargets>> => {
        onTargets?.(session, actor, cancel);
        return { ok: targets };
      },
      openSession: async () => { throw new Error("unused"); },
      devCreateUser: async () => { throw new Error("unused"); },
      ownsSession: async () => { throw new Error("unused"); },
      workbenchSession: async () => { throw new Error("unused"); },
      sessionInfo: async () => { throw new Error("unused"); },
      upload: async () => { throw new Error("unused"); },
      execute: async () => { throw new Error("unused"); },
      login: async () => { throw new Error("unused"); },
      completeSetup: async () => { throw new Error("unused"); },
      ping: async () => ({ ok: null }),
    },
    activeQueries,
    warehouse: async () => { throw new Error("unused"); },
  };
}

describe("AccountService queryTargets AI visibility", () => {
  it("shows and cancels only the owner's or an OPERATE holder's AI query", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const adminSession = await sessionKey(admin);
    const aliceSession = await sessionKey(alice);
    const adminUser = h.account.sessionInfo(adminSession).user_id!;
    const aliceUser = h.account.sessionInfo(aliceSession).user_id!;
    const wh = h.id("WH");
    const wh2 = h.id("WH2");
    const active = (h.account as unknown as {
      activeAiQueries: Map<string, {
        queryId: string;
        userId: string;
        warehouseId: string;
        tag: string;
        abort: AbortController;
      }>;
    }).activeAiQueries;
    const add = (queryId: string, userId: string, warehouseId: string, tag: string) => {
      const entry = { queryId, userId, warehouseId, tag, abort: new AbortController() };
      active.set(queryId.toLowerCase(), entry);
      return entry;
    };
    const adminOnWh = add(Q1, adminUser, wh, "admin-wh");
    const aliceOnWh = add(Q2, aliceUser, wh, "alice-wh");
    const adminOnWh2 = add(Q3, adminUser, wh2, "admin-wh2");
    const aliceOnWh2 = add(Q4, aliceUser, wh2, "alice-wh2");

    const adminView = h.account.queryTargets(adminSession);
    expect(adminView.ai?.map((query) => query.query_id)).toEqual([Q1, Q2, Q3, Q4]);
    expect(adminView.ai?.find((query) => query.query_id === Q2)).toEqual({
      query_id: Q2,
      query_tag: "alice-wh",
      warehouse_id: wh,
    });

    const aliceView = h.account.queryTargets(aliceSession);
    expect(aliceView.ai).toEqual([
      { query_id: Q2, query_tag: "alice-wh", warehouse_id: wh },
      { query_id: Q4, query_tag: "alice-wh2", warehouse_id: wh2 },
    ]);
    const unauthorized = h.account.queryTargets(aliceSession, undefined, Q1);
    expect(unauthorized.cancelled).toBeUndefined();
    expect(unauthorized.ai?.map((query) => query.query_id)).toEqual([Q2, Q4]);
    expect(adminOnWh.abort.signal.aborted).toBe(false);

    // A warehouse OPERATE holder can cancel another user's AI query.
    const operated = h.account.queryTargets(adminSession, undefined, Q2);
    expect(operated.cancelled).toBe(true);
    expect(aliceOnWh.abort.signal.aborted).toBe(true);
    expect((aliceOnWh.abort.signal.reason as CoreFailure).code).toBe("QUERY_CANCELLED");

    const own = h.account.queryTargets(aliceSession, undefined, Q4);
    expect(own.cancelled).toBe(true);
    expect(aliceOnWh2.abort.signal.aborted).toBe(true);
    expect((aliceOnWh2.abort.signal.reason as CoreFailure).code).toBe("QUERY_CANCELLED");
    expect(adminOnWh.abort.signal.aborted).toBe(false);
    expect(adminOnWh2.abort.signal.aborted).toBe(false);
  });
});

describe("query control HTTP", () => {
  it("lists and cancels a gate query only for its owner or an OPERATE holder", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const engine = h.engine("WH");
    engine.execHold = new Promise(() => {});
    const running = h.sql(admin, "SELECT 1");
    const started = Date.now();
    while (engine.received.length === 0) {
      if (Date.now() - started > 2000) throw new Error("statement did not reach the engine");
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    const queryId = engine.received[0]!.query_id!;

    const adminList = await h.app.request("/v1/queries/active", {
      headers: { authorization: "Bearer " + admin },
    });
    expect(adminList.status).toBe(200);
    const adminQueries = (await adminList.json()) as { queries: { query_id: string }[] };
    expect(adminQueries.queries.map((query) => query.query_id)).toContain(queryId);

    const aliceList = await h.app.request("/v1/queries/active", {
      headers: { authorization: "Bearer " + alice },
    });
    expect(aliceList.status).toBe(200);
    const aliceQueries = (await aliceList.json()) as { queries: { query_id: string }[] };
    expect(aliceQueries.queries.map((query) => query.query_id)).not.toContain(queryId);

    const denied = await h.sql(alice, `SELECT SYSTEM$CANCEL_QUERY('${queryId}')`);
    expect(denied.status).toBe(404);
    expect(await errorCode(denied)).toBe("OBJECT_NOT_FOUND");

    const cancelled = await h.sql(admin, `SELECT SYSTEM$CANCEL_QUERY('${queryId}')`);
    expect(cancelled.status).toBe(200);
    expect((await cancelled.json()) as { rows: unknown[][] }).toMatchObject({ rows: [[queryId]] });
    const result = await running;
    expect(result.status).toBe(499);
    expect(await errorCode(result)).toBe("QUERY_CANCELLED");
  });
});

describe("queryControl", () => {
  it("merges visible AI queries and removes duplicates already returned by the gate", async () => {
    const calls: { warehouse: string; user: string; operate: boolean; cancel?: string }[] = [];
    let targetArgs: unknown[] = [];
    const deps = makeDeps(
      {
        user: USER,
        targets: [{ warehouse: WH_A, operate: false }],
        ai: [
          { query_id: Q1, query_tag: "tag-ai", warehouse_id: WH_A },
          { query_id: Q2, query_tag: "tag-provider", warehouse_id: WH_B },
        ],
      },
      async (warehouse, user, operate, cancel) => {
        calls.push({ warehouse, user, operate, ...(cancel === undefined ? {} : { cancel }) });
        return Response.json({
          queries: [
            { query_id: Q1, query_tag: "tag-gate", warehouse_id: WH_A },
            { query_id: Q3, query_tag: "tag-other", warehouse_id: WH_A },
          ],
        });
      },
      (...args) => { targetArgs = args; },
    );
    const response = await queryControl(deps, "session");
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({
      queries: [
        { query_id: Q1, query_tag: "tag-gate", warehouse_id: WH_A },
        { query_id: Q3, query_tag: "tag-other", warehouse_id: WH_A },
        { query_id: Q2, query_tag: "tag-provider", warehouse_id: WH_B },
      ],
    });
    expect(calls).toEqual([{ warehouse: WH_A, user: USER, operate: false }]);
    expect(targetArgs).toEqual(["session", undefined, undefined]);
  });

  it("cancels an account-only AI query and still asks the gate to stop a concurrent read", async () => {
    const calls: { warehouse: string; user: string; operate: boolean; cancel?: string }[] = [];
    const targetArgs: unknown[] = [];
    const deps = makeDeps(
      {
        user: USER,
        targets: [],
        ai: [{ query_id: Q1, query_tag: "tag-ai", warehouse_id: WH_A }],
        cancelled: true,
      },
      async (warehouse, user, operate, cancel) => {
        calls.push({ warehouse, user, operate, ...(cancel === undefined ? {} : { cancel }) });
        return new Response(null, { status: 404 });
      },
      (...args) => { targetArgs.push(args); },
    );
    const response = await queryControl(deps, "session", Q1);
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({
      route: "control",
      columns: [{ name: "SYSTEM$CANCEL_QUERY", type: "VARCHAR" }],
      rows: [[Q1]],
    });
    expect(calls).toEqual([{ warehouse: WH_A, user: USER, operate: false, cancel: Q1 }]);
    expect(targetArgs).toEqual([["session", undefined, Q1]]);
  });

  it("returns the gate cancellation result when the same AI query is also reading on the gate", async () => {
    const calls: string[] = [];
    const deps = makeDeps(
      {
        user: USER,
        targets: [{ warehouse: WH_A, operate: true }],
        ai: [{ query_id: Q1, query_tag: "tag-ai", warehouse_id: WH_A }],
        cancelled: true,
      },
      async (warehouse, _user, _operate, cancel) => {
        calls.push(`${warehouse}:${cancel}`);
        return Response.json({
          route: "control",
          columns: [{ name: "SYSTEM$CANCEL_QUERY", type: "VARCHAR" }],
          rows: [[Q1]],
        });
      },
    );
    const response = await queryControl(deps, "session", Q1);
    expect(response.status).toBe(200);
    expect(calls).toEqual([`${WH_A}:${Q1}`]);
  });

  it("keeps OBJECT_NOT_FOUND when the actor cannot see or cancel the query", async () => {
    const calls: string[] = [];
    const deps = makeDeps(
      {
        user: USER,
        targets: [{ warehouse: WH_A, operate: false }],
      },
      async (warehouse, _user, _operate, cancel) => {
        calls.push(`${warehouse}:${cancel}`);
        return new Response(null, { status: 404 });
      },
    );
    try {
      await queryControl(deps, "session", Q1);
      throw new Error("expected rejection");
    } catch (error) {
      expect(error).toBeInstanceOf(CoreFailure);
      expect((error as CoreFailure).code).toBe("OBJECT_NOT_FOUND");
    }
    expect(calls).toEqual([`${WH_A}:${Q1}`]);
  });
});
