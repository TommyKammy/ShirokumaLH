// サイズとサイズの変更（計画1A-03のステップ3。仕様書 §6.2・§6.3）。新しいサイズのインスタンスを起動して新しい文を
// そちらへ送り、実行中の文は元のサイズで完了する。2つのインスタンスが同時に動いた時間を `SHOW WAREHOUSES` に出す。
// 費用の上限で2つ目を起動できなければ、前のサイズの文が終わってから止めて起動する。
import { describe, expect, it } from "vitest";
import { Harness, deferred, errorCode } from "./harness";

const SELECT = "SELECT 1";

async function row(h: Harness, token: string, name: string): Promise<Record<string, unknown>> {
  const res = await h.ok(token, `SHOW WAREHOUSES LIKE '${name}'`);
  const body = (await res.json()) as { columns: { name: string }[]; rows: unknown[][] };
  if (body.rows.length !== 1) throw new Error(`no warehouse ${name}`);
  return Object.fromEntries(body.columns.map((c, i) => [c.name, body.rows[0]?.[i]]));
}

async function eventually(cond: () => boolean | Promise<boolean>, ms = 2_000): Promise<void> {
  const until = Date.now() + ms;
  while (!(await cond())) {
    if (Date.now() > until) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
}

/** クライアントと同じく、応答の本文を読み終える（読み終えるまで、文はそのサイズのインスタンスを使う）。 */
async function drain(p: Promise<Response>): Promise<Response> {
  const res = await p;
  await res.arrayBuffer();
  return res;
}

async function setup() {
  const h = new Harness({ reconcile: true });
  const admin = await h.open("ADMIN");
  await h.ok(admin, "USE ROLE ACCOUNTADMIN");
  await h.ok(admin, "CREATE WAREHOUSE wh");
  return { h, admin, engine: h.engine("WH") };
}

describe("サイズの変更（仕様書 §6.2）", () => {
  it("新しいサイズを起動して切り替え、実行中の文は元のサイズで完了する。同時に動いた時間を出す", async () => {
    const { h, admin, engine } = await setup();
    const hold = deferred();
    engine.execHold = hold.promise;
    const old = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    // 2つのインスタンスが同時に動いている。
    expect([...engine.runningSizes].sort()).toEqual(["SMALL", "XSMALL"]);
    let r = await row(h, admin, "WH");
    expect([r.state, r.size]).toEqual(["STARTED", "SMALL"]);
    expect(r.resize_overlap_since).not.toBeNull();
    expect(r.last_resize_overlap_ms).toBeNull();
    // 新しい文は新しいサイズへ。
    engine.execHold = undefined;
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    expect(engine.receivedSizes).toEqual(["XSMALL", "SMALL"]);
    // 前のサイズの文が終わったら、前のインスタンスを止めて、同時に動いた時間を記録する。
    hold.resolve();
    expect((await drain(old)).status).toBe(200);
    await eventually(() => !engine.runningSizes.has("XSMALL"));
    await eventually(async () => (await row(h, admin, "WH")).resize_overlap_since === null);
    r = await row(h, admin, "WH");
    expect(typeof r.last_resize_overlap_ms).toBe("number");
    expect(r.last_resize_overlap_ms as number).toBeGreaterThanOrEqual(0);
    expect([...engine.runningSizes]).toEqual(["SMALL"]);
  });

  it("実行中の文がなければ、前のサイズはすぐに止める", async () => {
    const { h, admin, engine } = await setup();
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = MEDIUM");
    expect(engine.startedSizes).toEqual(["XSMALL", "MEDIUM"]);
    expect(engine.stoppedSizes).toEqual(["XSMALL"]);
    const r = await row(h, admin, "WH");
    expect([r.state, r.size, r.resize_overlap_since]).toEqual(["STARTED", "MEDIUM", null]);
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    expect(engine.receivedSizes).toEqual(["MEDIUM"]);
  });

  it("費用の上限で2つ目を起動できなければ、前のサイズの文が終わってから止めて起動する（重ならない）", async () => {
    const { h, admin, engine } = await setup();
    engine.maxInstances = 1;
    const hold = deferred();
    engine.execHold = hold.promise;
    const old = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    expect((await row(h, admin, "WH")).state).toBe("RESIZING");
    // 新しい文は、前のサイズに送らずに切り替えを待つ。
    const next = h.sql(admin, SELECT);
    await new Promise((r) => setTimeout(r, 20));
    expect(engine.received.length).toBe(1);
    engine.execHold = undefined;
    hold.resolve();
    expect((await drain(old)).status).toBe(200);
    expect((await next).status).toBe(200);
    expect(engine.receivedSizes).toEqual(["XSMALL", "SMALL"]);
    expect(engine.stoppedSizes).toEqual(["XSMALL"]);
    const r = await row(h, admin, "WH");
    expect([r.state, r.size, r.resize_overlap_since, r.last_resize_overlap_ms]).toEqual(["STARTED", "SMALL", null, null]);
  });

  it("費用の上限で許されないサイズへの変更は WAREHOUSE_SIZE_NOT_AVAILABLE で、元のサイズで動き続ける", async () => {
    const { h, admin, engine } = await setup();
    engine.unavailable.add("MEDIUM");
    const res = await h.sql(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = MEDIUM");
    expect(await errorCode(res)).toBe("WAREHOUSE_SIZE_NOT_AVAILABLE");
    const r = await row(h, admin, "WH");
    expect([r.state, r.size]).toEqual(["STARTED", "XSMALL"]);
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    expect(engine.receivedSizes).toEqual(["XSMALL"]);
  });

  it("許されないサイズのウェアハウスは、起動のときに WAREHOUSE_SIZE_NOT_AVAILABLE", async () => {
    const h = new Harness({ reconcile: true });
    const admin = await h.open("ADMIN");
    await h.ok(admin, "USE ROLE ACCOUNTADMIN");
    h.engine("BIG").unavailable.add("MEDIUM");
    await h.ok(admin, "CREATE WAREHOUSE big WAREHOUSE_SIZE = MEDIUM");
    expect((await row(h, admin, "BIG")).state).toBe("SUSPENDED");
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("WAREHOUSE_SIZE_NOT_AVAILABLE");
    expect(await errorCode(await h.sql(admin, "ALTER WAREHOUSE big RESUME"))).toBe("WAREHOUSE_SIZE_NOT_AVAILABLE");
    // 停止中のサイズの変更は、次の起動から使う。
    await h.ok(admin, "ALTER WAREHOUSE big SET WAREHOUSE_SIZE = SMALL");
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    expect(h.engine("BIG").receivedSizes).toEqual(["SMALL"]);
  });

  it("同時に動いている間に止めたら、両方のインスタンスを止める", async () => {
    const { h, admin, engine } = await setup();
    const hold = deferred();
    engine.execHold = hold.promise;
    const old = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    expect((await row(h, admin, "WH")).state).toBe("SUSPENDING");
    hold.resolve();
    expect((await drain(old)).status).toBe(200);
    await eventually(async () => (await row(h, admin, "WH")).state === "SUSPENDED");
    expect(engine.running).toBe(false);
    const r = await row(h, admin, "WH");
    expect([r.size, r.resize_overlap_since]).toEqual(["SMALL", null]);
    expect(typeof r.last_resize_overlap_ms).toBe("number");
  });

  it("動いているサイズの確認を待つ間に切り替わっても、その文のために前のサイズを止めない", async () => {
    const { h, admin, engine } = await setup();
    const hold = deferred();
    engine.checkHold = hold.promise;
    const old = h.sql(admin, SELECT);
    await eventually(() => engine.ensures >= 2);
    engine.checkHold = undefined;
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    expect(engine.runningSizes.has("XSMALL")).toBe(true);
    hold.resolve();
    expect((await drain(old)).status).toBe(200);
    expect(engine.receivedSizes).toEqual(["XSMALL"]);
    await eventually(() => !engine.runningSizes.has("XSMALL"));
  });

  it("切り替えを待つ間に自動停止の判断が来ても、新しい文は前のサイズに送らない", async () => {
    const { h, admin, engine } = await setup();
    engine.maxInstances = 1;
    const hold = deferred();
    engine.execHold = hold.promise;
    const old = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    await h.gate("WH").alarm();
    const next = h.sql(admin, SELECT);
    await new Promise((r) => setTimeout(r, 20));
    expect(engine.received.length).toBe(1);
    engine.execHold = undefined;
    hold.resolve();
    expect((await drain(old)).status).toBe(200);
    expect((await next).status).toBe(200);
    expect(engine.receivedSizes).toEqual(["XSMALL", "SMALL"]);
    expect((await row(h, admin, "WH")).state).toBe("STARTED");
  });

  it("同時に動いた時間の終わりを知らせられなければ、後で知らせ直す", async () => {
    const { h, admin, engine } = await setup();
    const hold = deferred();
    engine.execHold = hold.promise;
    const old = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    h.link("WH").down = true;
    hold.resolve();
    expect((await drain(old)).status).toBe(200);
    await eventually(() => !engine.runningSizes.has("XSMALL"));
    expect((await row(h, admin, "WH")).resize_overlap_since).not.toBeNull();
    h.link("WH").down = false;
    await h.gate("WH").alarm();
    const r = await row(h, admin, "WH");
    expect(r.resize_overlap_since).toBeNull();
    expect(typeof r.last_resize_overlap_ms).toBe("number");
  });

  it("作り直した門は、残っているほかのサイズのインスタンスを止める", async () => {
    const { h, admin, engine } = await setup();
    await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = NULL");
    // 門を捨てても実体は残る（ネイティブ版のプロセス）。作り直した門は、動いているサイズを知らない。
    h.gates.get("WH")?.dispose();
    h.gates.delete("WH");
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    await eventually(() => !engine.runningSizes.has("XSMALL"));
    expect([...engine.runningSizes]).toEqual(["SMALL"]);
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    expect(engine.running).toBe(false);
  });

  it("切り替えを待つ文も、キューの上限で QUEUE_TIMEOUT になり、ABORT ALL QUERIES で中断する", async () => {
    const { h, admin, engine } = await setup();
    engine.maxInstances = 1;
    const hold = deferred();
    engine.execHold = hold.promise;
    const old = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    const other = await h.open("ADMIN");
    await h.ok(other, "USE ROLE ACCOUNTADMIN");
    await h.ok(other, "USE WAREHOUSE wh");
    await h.ok(other, "ALTER SESSION SET STATEMENT_QUEUED_TIMEOUT_IN_SECONDS = 1");
    expect(await errorCode(await h.sql(other, SELECT))).toBe("QUEUE_TIMEOUT");
    const waiting = h.sql(admin, SELECT);
    await new Promise((r) => setTimeout(r, 20));
    await h.ok(other, "ALTER WAREHOUSE wh ABORT ALL QUERIES");
    expect(await errorCode(await waiting)).toBe("QUERY_CANCELLED");
    expect(await errorCode(await old)).toBe("QUERY_CANCELLED");
    hold.resolve();
    expect(engine.received.length).toBe(1);
  });

  it("前の変更の起動に失敗しても、その後の別のサイズへの変更は消えない", async () => {
    const { h, admin, engine } = await setup();
    const start = deferred();
    engine.startHold = start.promise;
    engine.unavailable.add("SMALL");
    // SMALL の起動の失敗が分かる前に、MEDIUM への変更を出す。
    const toSmall = h.sql(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    await eventually(() => engine.startedSizes.includes("SMALL"));
    const toMedium = h.sql(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = MEDIUM");
    await new Promise((r) => setTimeout(r, 20));
    engine.startHold = undefined;
    start.resolve();
    expect(await errorCode(await toSmall)).toBe("WAREHOUSE_SIZE_NOT_AVAILABLE");
    expect((await toMedium).status).toBe(200);
    expect(engine.runningSizes.has("MEDIUM")).toBe(true);
    const r = await row(h, admin, "WH");
    expect([r.state, r.size]).toEqual(["STARTED", "MEDIUM"]);
  });

  it("切り替えの知らせに失敗したら、自動停止しないウェアハウスでも後で知らせ直す", async () => {
    const { h, admin, engine } = await setup();
    await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = NULL");
    h.link("WH").failEvent = "resize_";
    expect((await h.sql(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL")).status).not.toBe(200);
    expect((await row(h, admin, "WH")).state).toBe("RESIZING");
    expect(engine.runningSizes.has("SMALL")).toBe(true);
    h.link("WH").failEvent = undefined;
    await h.gate("WH").alarm();
    const r = await row(h, admin, "WH");
    expect([r.state, r.size]).toEqual(["STARTED", "SMALL"]);
  });

  it("前のサイズは、実行中の文の結果の本文を送り終えるまで止めない", async () => {
    const { h, admin, engine } = await setup();
    const body = deferred();
    engine.bodyHold = body.promise;
    const res = await h.sql(admin, SELECT);
    expect(res.status).toBe(200);
    engine.bodyHold = undefined;
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    await new Promise((r) => setTimeout(r, 20));
    expect(engine.runningSizes.has("XSMALL")).toBe(true);
    // 本文を送っている間は、門を捨ててよい状態にしない（ネイティブ版の門の上限）。
    expect(h.gate("WH").isIdle()).toBe(false);
    body.resolve();
    expect((await res.arrayBuffer()).byteLength).toBeGreaterThan(0);
    await eventually(() => !engine.runningSizes.has("XSMALL"));
    expect((await row(h, admin, "WH")).resize_overlap_since).toBeNull();
  });

  it("UNSET WAREHOUSE_SIZE も、XSMALL を起動できなければエラーにして元のサイズで動き続ける", async () => {
    const { h, admin, engine } = await setup();
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    engine.unavailable.add("XSMALL");
    expect(await errorCode(await h.sql(admin, "ALTER WAREHOUSE wh UNSET WAREHOUSE_SIZE"))).toBe("WAREHOUSE_SIZE_NOT_AVAILABLE");
    const r = await row(h, admin, "WH");
    expect([r.state, r.size]).toEqual(["STARTED", "SMALL"]);
  });

  it("止められなかった後の立て直しでも、文が実行中のインスタンスは止めない", async () => {
    const { h, admin, engine } = await setup();
    engine.maxInstances = 2;
    const hold = deferred();
    engine.execHold = hold.promise;
    const old = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    // MEDIUM は2つ目までしか起動できず、空いている SMALL を止めようとして一度失敗する。
    engine.failStops = 1;
    await h.sql(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = MEDIUM");
    await new Promise((r) => setTimeout(r, 20));
    expect(engine.runningSizes.has("XSMALL")).toBe(true);
    hold.resolve();
    expect((await drain(old)).status).toBe(200);
    expect(engine.receivedSizes[0]).toBe("XSMALL");
    await eventually(() => !engine.runningSizes.has("XSMALL"));
  });

  it("ABORT ALL QUERIES は、前のサイズで実行中の文もそのインスタンスで中断する", async () => {
    const { h, admin, engine } = await setup();
    engine.execHold = new Promise(() => undefined);
    const old = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    await h.ok(admin, "ALTER WAREHOUSE wh ABORT ALL QUERIES");
    expect(await errorCode(await old)).toBe("QUERY_CANCELLED");
    await eventually(() => !engine.runningSizes.has("XSMALL"));
  });
});
