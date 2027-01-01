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
    await send("COMMIT", "ORIGINAL");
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

it("drains all overlapping point writes before admitting a mixed MERGE", async () => {
  const db = new DatabaseSync(":memory:");
  try {
    const dispatch = transactions(db);
    const session = {database:"D",schema:"S"} as SessionInfo;
    const core = {call:({statements}:{statements:string[]})=>({
      table:"T",keys:[statements[0]!.slice(-1)],sql:"MERGE"
    })} as unknown as CoreWasm;
    const active:string[]=[];
    const release=new Map<string,()=>void>();
    const send=(id:string,text:string)=>dispatch(core,id,text,session,id,async sql=>{
      if(sql!=="ROLLBACK"){
        active.push(sql);
        await new Promise<void>(resolve=>release.set(id,resolve));
      }
      return new Response();
    });
    const inputs=["UPDATE T SET v=v+1 WHERE id=1","UPDATE T SET v=v+2 WHERE id=2","UPDATE T SET v=v+3 WHERE id=3","DELETE FROM T WHERE id=4","UPDATE T SET v=v+3 WHERE id=5"];
    for(const [i,sql] of inputs.entries()){
      await send(String(i),"BEGIN");
      await send(String(i),sql);
    }
    const jobs=inputs.map((_,i)=>send(String(i),"COMMIT"));
    const tick=()=>new Promise(resolve=>setTimeout(resolve,0));
    await tick();
    expect(active).toEqual(inputs.slice(0,2));
    release.get("1")!();
    await tick();
    expect(active).toHaveLength(2);
    release.get("0")!();
    await tick();
    expect(active).toEqual(inputs.slice(0,3));
    release.get("2")!();
    await tick();
    expect(active[3]).toBe("MERGE");
    release.get("3")!();
    await tick();
    expect(active[4]).toBe(inputs[4]);
    release.get("4")!();
    await Promise.all(jobs);
  } finally { db.close(); }
});

it("resumes confirmed publication without submitting the atomic write again", async () => {
  const db = new DatabaseSync(":memory:");
  try {
    let attempts = 0;
    const account = {
      publishAtomic(id: string) {
        expect(id).toBe("op1");
        if (++attempts === 1) throw new Error("publication interrupted");
      },
    } as unknown as import("../src/account/service").AccountService;
    const restart = () => transactions(db, Date.now, { account, url: "unused" });
    let dispatch = restart();
    const core = {
      call: ({ statements }: { statements: string[] }) => ({ table: statements[0] }),
    } as unknown as CoreWasm;
    const session = { database: "D", schema: "S" } as SessionInfo;
    const payload = {
      context: JSON.stringify([null, null, "D", "S", null]),
      statements: ["T", "U"], locks: [], pending: "op1", confirmed: [{}, {}],
    };
    db.prepare("INSERT INTO point_batches VALUES (?,?)").run("a", JSON.stringify(payload));
    const retry = (id?: string) =>
      dispatch(core, "a", "COMMIT", session, id, async () => new Response());
    await expect(retry()).rejects.toMatchObject({ code: "OPERATION_OUTCOME_UNKNOWN" });
    dispatch = restart();
    expect((await retry()).ok).toBe(true);
    expect((await retry("op1")).ok).toBe(true);
    expect(attempts).toBe(2);
  } finally {
    db.close();
  }
});

it.each([[true,false],[false,true],[true,true]])("fences table and point writers across restarts (%s,%s)", async (first, second) => {
  const db = new DatabaseSync(":memory:");
  try {
    const core = { call: ({statements}: {statements:string[]}) =>
      ({table:"T", keys:statements[0]==="condition" ? [] : ["1"], sql:"UPDATE"}) } as unknown as CoreWasm;
    const session = {database:"D",schema:"S"} as SessionInfo;
    let dispatch = transactions(db);
    const send = (key:string, sql:string) => dispatch(core,key,sql,session,undefined,async()=>new Response());
    await send("a","BEGIN");
    await send("a",first?"condition":"point");
    dispatch = transactions(db);
    await send("b","BEGIN");
    await expect(send("b",second?"condition":"point")).rejects.toThrow("reserved");
    await send("a","ROLLBACK");
    await send("b","ROLLBACK");
    await send("b","BEGIN");
    await send("b","condition");
  } finally { db.close(); }
});

it("binds original input DML before even an empty capture and preserves read errors", async () => {
  const db = new DatabaseSync(":memory:");
  try {
    const sql = "INSERT INTO T SELECT ID FROM S";
    const core = { call: ({statements}: {statements:string[]}) =>
      statements[0] === sql ? {table:"T", deferred:true} : {table:"S", read:true, sql:"SELECT ID FROM S"}
    } as unknown as CoreWasm;
    const session = {database:"D", schema:"S"} as SessionInfo;
    let denied = true;
    const account = { checkTransactionInput(_key:string, text:string) {
      expect(text).toBe(sql);
      if (denied) throw new Error("Write denied");
    }} as unknown as import("../src/account/service").AccountService;
    const dispatch = transactions(db, Date.now, {account, url:""});
    const missing = new Response("missing source", {status:404});
    const send = (text:string) => dispatch(core,"a",text,session,undefined,async query =>
      query.startsWith("SELECT") ? missing : new Response());
    await send("BEGIN");
    await expect(send(sql)).rejects.toThrow("Write denied");
    await send("ROLLBACK");
    denied = false;
    await send("BEGIN");
    expect(await send(sql)).toBe(missing);
    await expect(send("COMMIT")).rejects.toThrow("Transaction aborted");
  } finally { db.close(); }
});

it("allows a write-only destination to retain deferred execution", async () => {
  const {captureSource} = await import("../src/node/transaction-source");
  const {tableFromArrays, tableToIPC} = await import("apache-arrow");
  const bytes = tableToIPC(tableFromArrays({ID: new Int32Array([1])}));
  const core = {call: () => ({read:true, table:"S", sql:"SELECT ID FROM S"})} as unknown as CoreWasm;
  const plan = await captureSource(core, new Map(), "T", "INSERT INTO T SELECT ID FROM S",
    async sql => sql.includes("FROM T") ? Response.json({error:{code:"INSUFFICIENT_PRIVILEGES"}},{status:403}) : new Response(new Uint8Array(bytes)));
  expect(plan).toBeUndefined();
  const denied = new Response("Policy rejected",{status:403});
  await expect(captureSource(core, new Map(), "T", "INSERT INTO T SELECT ID FROM S",
    async sql => sql.includes("FROM T") ? denied : new Response(new Uint8Array(bytes)))).rejects.toBe(denied);
});

it.each([[2, 2], [1024, 2], [1025, 2]])("defers guarded file overlap checks to the engine at ID %i", async (id, expected) => {
  const db = new DatabaseSync(":memory:");
  try {
    const dispatch = transactions(db);
    const session = { database: "D", schema: "S" } as SessionInfo;
    const core = { call: ({ statements }: { statements: string[] }) => ({
      table: "T", keys: [Number(/id=(\d+)/.exec(statements[0]!)![1])], sql: "MERGE"
    }) } as unknown as CoreWasm;
    let release!: () => void;
    const pending = new Promise<void>(resolve => { release = resolve; });
    const active: string[] = [];
    const send = (key: string, sql: string) => dispatch(core, key, sql, session, key, async statement => {
      if (statement !== "ROLLBACK") {
        active.push(statement);
        await pending;
      }
      return new Response();
    });
    const keys = ["1", String(id)];
    for (const key of keys) {
      await send(key, "BEGIN");
      await send(key, `UPDATE t SET v=v+1 WHERE id=${key} AND units=2`);
    }
    const commits = keys.map(key => send(key, "COMMIT"));
    await new Promise(resolve => setTimeout(resolve, 0));
    const beforeRelease = active.length;
    release();
    await Promise.all(commits);
    expect(beforeRelease).toBe(expected);
    expect(active).toEqual(keys.map(key => `UPDATE t SET v=v+1 WHERE id=${key} AND units=2`));
  } finally { db.close(); }
});

it.each([true,false])("cleans a reversible Stream reservation after restart (rejected=%s)",async aborted=>{
  const db = new DatabaseSync(":memory:");
  try {
    const releases:unknown[]=[];
    const account = {atomicStream:(...args:unknown[])=>releases.push(args)} as unknown as import("../src/account/service").AccountService;
    const session={database:"D",schema:"S"} as SessionInfo;
    const dispatch=transactions(db,Date.now,{account,url:"http://localhost"});
    const send=(sql:string)=>dispatch({} as CoreWasm,"a",sql,session,undefined,async()=>new Response());
    await send("BEGIN");
    const input={name:"S",stream:"s",start:"1",end:"2"};
    const batch=JSON.parse(String(db.prepare("SELECT payload FROM point_batches").get()!.payload));
    db.prepare("UPDATE point_batches SET payload=?").run(JSON.stringify({...batch,input,aborted,releaseInterval:"id"}));
    await send("ROLLBACK");
    expect(releases).toEqual([["id",input,true]]);
    expect(db.prepare("SELECT * FROM point_batches").all()).toEqual([]);
  } finally {db.close();}
});

it.each(["pending","releaseInterval"])("cannot borrow another session's %s Stream operation",async field=>{
  const db = new DatabaseSync(":memory:");
  try {
    const input={name:"S",stream:"s",start:"1",end:"2"};
    const account={
      streamBoundary:async()=>input,
      bindAtomic:()=>({bindings:[{table:"t_1"}]}),
      atomicStream:()=>{throw new Error("unexpected reservation");},
    } as unknown as import("../src/account/service").AccountService;
    const dispatch=transactions(db,Date.now,{account,url:"unused"});
    const session={database:"D",schema:"S"} as SessionInfo;
    const core={call:({statements}:{statements:string[]})=>({table:statements[0]})} as unknown as CoreWasm;
    const row={context:JSON.stringify([null,null,"D","S",null]),statements:["T","U"],locks:[],input};
    const insert=db.prepare("INSERT INTO point_batches VALUES (?,?)");
    insert.run("a",JSON.stringify({...row,[field]:"OP1"}));
    insert.run("b",JSON.stringify(row));
    await expect(dispatch(core,"b","COMMIT",session,"op1",async()=>new Response())).rejects.toThrow("Another session owns");
  } finally {db.close();}
});

it("migrates a wide profile, expires it across restart and resets for pool reuse", async () => {
  const db = new DatabaseSync(":memory:");
  try {
    db.exec("CREATE TABLE integer_profiles(id TEXT PRIMARY KEY); INSERT INTO integer_profiles VALUES('a')");
    let now = 1;
    let dispatch = transactions(db, () => now);
    const core = {call: ({op,sql}: {op:string,sql:string}) =>
      op==="wide_integer_casts" && sql==="SELECT 1::INT" ? {sql:"SELECT 38"} : {sql}} as unknown as CoreWasm;
    const send = (key:string,sql="SELECT 1::INT") =>
      dispatch(core,key,sql,{} as SessionInfo,undefined,async text=>new Response(text));
    expect(await (await send("a")).text()).toBe("SELECT 38");
    expect(await (await send("b")).text()).toBe("SELECT 1::INT");
    now += 1800000;
    dispatch = transactions(db, () => now);
    await expect(send("a")).rejects.toThrow(/expired/);
    await send("a","ALTER SESSION SET INTEGER_MODE='NUMBER38'");
    expect(await (await send("a")).text()).toBe("SELECT 38");
    await send("a","BEGIN");
    now+=1800000;
    await expect(send("a")).rejects.toThrow(/expired/);
    await send("a","ROLLBACK");
    await expect(send("a")).rejects.toThrow(/expired/);
    await send("a","ALTER SESSION SET INTEGER_MODE='NUMBER38'");
    let release!: () => void;
    const pending = dispatch(core,"a","SELECT 1",{} as SessionInfo,undefined,async()=>{
      await new Promise<void>(done=>{release=done;});
      return new Response("ok");
    });
    now+=1;
    await send("a");
    now+=1800001;
    expect(await (await send("a")).text()).toBe("SELECT 38");
    await expect(send("a","RESET PUBLICATION SESSION")).rejects.toThrow(/active requests/);
    now+=1500000;
    release();
    await pending;
    now+=300000;
    expect(await (await send("a")).text()).toBe("SELECT 38");
    now+=1800000;
    await expect(send("a")).rejects.toThrow(/expired/);
    await send("a","RESET PUBLICATION SESSION");
    expect(await (await send("a")).text()).toBe("SELECT 1::INT");
    expect(db.prepare("SELECT * FROM integer_profiles").all()).toEqual([]);
  } finally { db.close(); }
});
