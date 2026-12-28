import { DatabaseSync } from "node:sqlite";
import { expect, it } from "vitest";
import { CoreFailure, type CoreWasm } from "../src/core/wasm";
import type { SessionInfo } from "../src/core/types";
import { transactions } from "../src/node/transactions";

it.each(["POLICY_VIOLATION", "INVALID_VALUE_FOR_TYPE", "OPERATION_OUTCOME_UNKNOWN"])(
  "preserves only unresolved COMMIT reservations across coordinator restart (%s)",
  async (code) => {
    const db = new DatabaseSync(":memory:");
    try {
      const core = { call: () => ({ table: "T", keys: [1], sql: "MERGE" }) } as unknown as CoreWasm;
      const session = { database: "D", schema: "S" } as SessionInfo;
      let dispatch = transactions(db);
      const send = (key: string, sql: string) =>
        dispatch(core, key, sql, session, "op1", async (text) => {
          if (text === "MERGE") {
            throw new CoreFailure({ code, message: code, status: 400, sqlstate: "00000" });
          }
          return new Response();
        });
      const update = "DELETE FROM T WHERE id=1";
      await send("a", "BEGIN");
      await send("a", update);
      await expect(send("a", "COMMIT")).rejects.toMatchObject({ code });
      dispatch = transactions(db, () => Date.now() + 3600000);
      await send("b", "BEGIN");
      if (code === "OPERATION_OUTCOME_UNKNOWN") {
        await expect(send("a", "ROLLBACK")).rejects.toThrow("Resolve pending");
        await expect(send("b", update)).rejects.toThrow("reserved");
      } else {
        await expect(send("a", "COMMIT")).rejects.toThrow("Transaction aborted");
        await send("a", "ROLLBACK");
        await send("b", update);
        await send("b", "ROLLBACK");
      }
    } finally {
      db.close();
    }
  },
);

it("replays a completed COMMIT through the original MERGE ledger after restart", async () => {
  const db = new DatabaseSync(":memory:");
  try {
    const core = { call: () => ({ table: "T", keys: [1], sql: "MERGE" }) } as unknown as CoreWasm;
    const session = { database: "D", schema: "S" } as SessionInfo;
    const calls: unknown[] = [];
    const send = (sql: string, op?: string) =>
      transactions(db)(core, "a", sql, session, op, async (text, id) => {
        calls.push([text, id]);
        return new Response();
      });
    await send("BEGIN");
    await send("DELETE FROM T WHERE id=1");
    await send("COMMIT", "original");
    await send("COMMIT", "original");
    expect(calls.slice(-2)).toEqual([["MERGE", "original"], ["MERGE", "original"]]);
    await send("BEGIN");
    await expect(send("COMMIT", "original")).rejects.toThrow("Cannot reuse");
    await send("ROLLBACK");
  } finally {
    db.close();
  }
});


it("expires abandoned reservations without silently resuming autocommit", async () => {
  const db = new DatabaseSync(":memory:");
  try {
    let now = 0;
    const dispatch = transactions(db, () => now);
    const core = { call: () => ({ table: "T", keys: ["1"], sql: "MERGE" }) } as unknown as CoreWasm;
    const send = (key: string, sql: string) =>
      dispatch(core, key, sql, {} as SessionInfo, undefined, async () => new Response());
    await send("a", "BEGIN");
    await send("a", "DELETE FROM t WHERE id=1");
    now += 1800000;
    await send("b", "BEGIN");
    await send("b", "DELETE FROM t WHERE id=1");
    await expect(send("a", "COMMIT")).rejects.toThrow("Transaction aborted");
    await send("a", "ROLLBACK");
    await send("b", "ROLLBACK");
  } finally {
    db.close();
  }
});

it("excludes direct DML and deferred reservations in both directions", async () => {
  const db = new DatabaseSync(":memory:");
  try {
    const core = {call: ({op}: {op:string}) => op === "classify"
      ? {simple_update:true, write_table:["D","S","T"]}
      : {table:"T", keys:["1"],sql:"MERGE"}} as unknown as CoreWasm;
    const context = {database:"D",schema:"S"} as SessionInfo;
    const dispatch = transactions(db);
    const send = (key:string, sql:string, run = async () => new Response()) =>
      dispatch(core,key,sql,context,"01947ca3-7ac6-7000-8000-000000000001",run);
    const direct = "UPDATE D.S.T SET v=1";
    await send("a","BEGIN");
    await send("a","DELETE FROM t WHERE id=1");
    await expect(send("b",direct)).rejects.toMatchObject({code:"COMMIT_CONFLICT"});
    await send("a","ROLLBACK");
    let finish!: (r: Response) => void;
    const pending = send("b",direct,() => new Promise<Response>(res => { finish=res; }));
    await send("a","BEGIN");
    await expect(send("a","DELETE FROM t WHERE id=1")).rejects.toMatchObject({code:"COMMIT_CONFLICT"});
    finish(new Response());
    await pending;
    await send("a","ROLLBACK");
    await send("a","BEGIN");
    await send("a","DELETE FROM t WHERE id=1");
  } finally { db.close(); }
});
