// 費用の上限（計画1A-03のステップ4。仕様書 §6.4）。同時に動くインスタンスの数・1日の実行時間・保存量。上限は
// デプロイの設定（limitsFromEnv）からアカウントに記録し、門が起動の前に許可を求める。
import { describe, expect, it } from "vitest";
import { limitsFromEnv, NO_LIMITS } from "../src/account/service";
import type { Limits } from "../src/core/types";
import { Harness, deferred, errorCode } from "./harness";

const SELECT = "SELECT 1";

async function eventually(cond: () => boolean | Promise<boolean>, ms = 3_000): Promise<void> {
  const until = Date.now() + ms;
  while (!(await cond())) {
    if (Date.now() > until) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
}

async function setup(limits: Partial<Limits>) {
  const h = new Harness({ reconcile: true, limits: { ...NO_LIMITS, ...limits } });
  const admin = await h.open("ADMIN");
  await h.ok(admin, "USE ROLE ACCOUNTADMIN");
  await h.ok(admin, "CREATE WAREHOUSE wh INITIALLY_SUSPENDED = TRUE");
  return { h, admin };
}

/** クライアントと同じく、応答の本文を読み終える（読み終えるまで、文はそのインスタンスを使う）。 */
async function drain(p: Promise<Response>): Promise<number> {
  const res = await p;
  await res.arrayBuffer();
  return res.status;
}

async function limitsRows(h: Harness, token: string): Promise<Record<string, [unknown, unknown]>> {
  const res = await h.ok(token, "SHOW LIMITS");
  const body = (await res.json()) as { rows: [string, unknown, unknown, string][] };
  return Object.fromEntries(body.rows.map(([name, limit, used]) => [name, [limit, used]]));
}

describe("費用の上限の設定（仕様書 §6.4）", () => {
  it("環境変数から読み、読めない値は起動を失敗させる", () => {
    expect(limitsFromEnv({})).toEqual(NO_LIMITS);
    expect(
      limitsFromEnv({ MAX_RUNNING_INSTANCES: "2", DAILY_RUN_SECONDS: "3600", STORAGE_LIMIT_BYTES: "1000", WARM_POOL_SIZE: "" }),
    ).toEqual({ max_instances: 2, daily_run_seconds: 3600, storage_bytes: 1000, warm_pool: 0 });
    expect(() => limitsFromEnv({ MAX_RUNNING_INSTANCES: "-1" })).toThrow(/MAX_RUNNING_INSTANCES/);
    expect(() => limitsFromEnv({ STORAGE_LIMIT_BYTES: "1e9" })).toThrow(/STORAGE_LIMIT_BYTES/);
  });

  it("SHOW LIMITS は ACCOUNTADMIN だけが見られる", async () => {
    const { h, admin } = await setup({ max_instances: 3, storage_bytes: 500 });
    const rows = await limitsRows(h, admin);
    expect(rows.running_instances).toEqual([3, 0]);
    expect(rows.storage).toEqual([500, 0]);
    expect(rows.daily_run_time).toEqual([null, 0]);
    await h.createUser(admin, "ALICE");
    const alice = await h.open("ALICE");
    expect(await errorCode(await h.sql(alice, "SHOW LIMITS"))).toBe("INSUFFICIENT_PRIVILEGES");
  });
});

describe("同時に動くインスタンスの数", () => {
  it("上限に達したら、ほかのウェアハウスは起動せずに RESOURCE_LIMIT_EXCEEDED を返す。止めたら起動できる", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    await h.ok(admin, "CREATE WAREHOUSE wh2 INITIALLY_SUSPENDED = TRUE");
    await h.ok(admin, "USE WAREHOUSE wh");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    await h.ok(admin, "USE WAREHOUSE wh2");
    const res = await h.sql(admin, SELECT);
    expect(await errorCode(res)).toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(h.engine("WH2").starts).toBe(0);
    // 起動できなかったウェアハウスは停止中に戻る。
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    await eventually(() => !h.engine("WH").running);
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
  });

  it("サイズの変更で2つ目を許されなければ、前のサイズを止めてから起動する", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    const engine = h.engine("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    await h.ok(admin, "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL");
    expect([...engine.runningSizes]).toEqual(["SMALL"]);
    expect(engine.stoppedSizes).toEqual(["XSMALL"]);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
  });

  it("改名の直後に前の名前の実体が残っていれば、新しい名前の実体は別に数える", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    const old = h.engine("WH");
    const hold = deferred();
    old.execHold = hold.promise;
    const running = h.sql(admin, SELECT);
    await eventually(() => old.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh RENAME TO wh2");
    // 前の名前の実体が文のために動いているので、2つ目は起動できない。
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(h.engine("WH2").starts).toBe(0);
    hold.resolve();
    expect(await drain(running)).toBe(200);
    await eventually(() => !old.running);
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
  });

  it("CREATE OR REPLACE で動いている実体を使い続けたら、前のオブジェクトIDの稼働を閉じて数え直す", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const running = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    // 実行中の文のために、置き換えた後も同じ実体が動き続ける。
    const before = h.link("WH").usageCalls.length;
    await h.ok(admin, "CREATE OR REPLACE WAREHOUSE wh");
    await h.ok(admin, "USE WAREHOUSE wh");
    hold.resolve();
    expect(await drain(running)).toBe(200);
    engine.execHold = undefined;
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
    // 止めてから起動し直すのではなく、枠を空けずに付け替える（その間にほかのウェアハウスに枠を取られない）。
    const calls = h.link("WH").usageCalls.slice(before);
    expect(calls.filter((c) => c.includes(" replaces "))).toHaveLength(1);
    expect(calls.filter((c) => c.startsWith("stop "))).toEqual([]);
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    await eventually(async () => (await limitsRows(h, admin)).running_instances?.[1] === 0);
  });

  it("削除したウェアハウスを止め直す門が作り直されても（記録の名前を忘れても）、門とサイズで稼働を閉じる", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    const engine = h.engine("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    engine.failStop = new Error("destroy failed");
    await h.ok(admin, "DROP WAREHOUSE wh");
    expect(engine.running).toBe(true);
    // DOの追い出し（記録の名前もオブジェクトIDも忘れる）。止め直しは、作り直された門のalarmで。
    h.gates.get("WH")?.dispose();
    h.gates.delete("WH");
    engine.failStop = undefined;
    await h.gate("WH").alarm();
    await eventually(() => !engine.running);
    await eventually(async () => (await limitsRows(h, admin)).running_instances?.[1] === 0);
    expect(h.link("WH").usageCalls).toContain("stop gate WH XSMALL");
  });

  it("アカウントが費用の上限の知らせに答えなければ、待ち続けずに AUTHORIZATION_UNAVAILABLE を返す", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    h.link("WH").usageHang = true;
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("AUTHORIZATION_UNAVAILABLE");
    expect(h.engine("WH").starts).toBe(0);
  });

  it("起動に失敗して止められなかった実体の稼働は、止め直して確かめるまで閉じない", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    await h.ok(admin, "USE WAREHOUSE wh");
    const engine = h.engine("WH");
    engine.failStart = new Error("container failed to start");
    engine.failStop = new Error("destroy failed");
    expect((await h.sql(admin, SELECT)).status).not.toBe(200);
    // 起動の失敗（start_failed）でも閉じない（Containerが動き続けているかもしれない）。
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
    engine.failStart = undefined;
    engine.failStop = undefined;
    await h.gate("WH").alarm();
    await eventually(async () => (await limitsRows(h, admin)).running_instances?.[1] === 0);
  });

  it("削除で止めた後に停止を知らせられなくても、alarmで知らせ直す", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    const engine = h.engine("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    h.link("WH").failInstanceStop = true;
    await h.ok(admin, "DROP WAREHOUSE wh");
    await eventually(() => !engine.running);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
    h.link("WH").failInstanceStop = false;
    await h.gate("WH").alarm();
    await eventually(async () => (await limitsRows(h, admin)).running_instances?.[1] === 0);
  });

  it("起動の許可の答えが届かなくても、記録されたかもしれない稼働をalarmで閉じる", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    await h.ok(admin, "USE WAREHOUSE wh");
    h.link("WH").startReplyLost = true;
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("AUTHORIZATION_UNAVAILABLE");
    expect(h.engine("WH").starts).toBe(0);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
    h.link("WH").startReplyLost = false;
    // 実体を止めて確かめるまでは閉じない（門が作り直された後なら、前からの実体が動いているかもしれない）。
    h.engine("WH").failStop = new Error("destroy failed");
    await h.gate("WH").alarm().catch(() => undefined);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
    h.engine("WH").failStop = undefined;
    await h.gate("WH").alarm();
    await eventually(async () => (await limitsRows(h, admin)).running_instances?.[1] === 0);
    // 知らせ終えた後は、ふつうに起動できる。
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
  });

  it("止めた知らせが届かなくても、ウェアハウスが停止中になれば稼働を閉じる", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    h.link("WH").failInstanceStop = true;
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    await eventually(async () => (await limitsRows(h, admin)).running_instances?.[1] === 0);
  });
});

describe("1日の実行時間", () => {
  it("使い切ったら、動いているウェアハウスを止め、新しい起動を断る", async () => {
    const { h, admin } = await setup({ daily_run_seconds: 1 });
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const running = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    // 実行中の文が終わるのを待ってから止める（SUSPENDING）。止める途中に来たクエリで起動し直さない。
    await new Promise((r) => setTimeout(r, 1_100));
    expect(engine.running).toBe(true);
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(engine.received.length).toBe(1);
    hold.resolve();
    expect((await running).status).toBe(200);
    await eventually(() => !engine.running);
    expect(h.link("WH").usageCalls).toContain("renew");
    const res = await h.sql(admin, SELECT);
    expect(await errorCode(res)).toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(engine.starts).toBe(1);
  });

  it("門が作り直された後（確かめ直す時刻を忘れた）も、alarmで確かめ直して止める", async () => {
    const { h, admin } = await setup({ daily_run_seconds: 1 });
    await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = 0");
    const engine = h.engine("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    // DOの追い出し（メモリの予定は消え、DOのalarmだけが残る）。
    h.gates.get("WH")?.dispose();
    h.gates.delete("WH");
    await new Promise((r) => setTimeout(r, 1_100));
    await h.gate("WH").alarm();
    await eventually(() => !engine.running);
  });

  it("起動に失敗して止め損ねた（SUSPENDED の）まま門が作り直され、使い切っていたら、枠を返してから実体を止める", async () => {
    const { h, admin } = await setup({ daily_run_seconds: 1 });
    await h.ok(admin, "USE WAREHOUSE wh");
    const engine = h.engine("WH");
    // 起動に失敗し、止めることにも失敗した（Containerは動き続けている）。
    engine.failStart = new Error("container failed to start");
    engine.failStop = new Error("destroy failed");
    expect((await h.sql(admin, SELECT)).status).not.toBe(200);
    engine.runningSizes.add("XSMALL");
    h.gates.get("WH")?.dispose();
    h.gates.delete("WH");
    engine.failStart = undefined;
    engine.failStop = undefined;
    await new Promise((r) => setTimeout(r, 1_100));
    // 文の枠を持ったまま判断する経路（エンジンを文ではない処理に使う）。
    await expect(h.gate("WH").use(async () => undefined)).rejects.toThrow();
    await eventually(() => !engine.running);
  });

  it("起動した後 ready を知らせられず（RESUMING のまま）門が作り直され、使い切っていたら実体を止める", async () => {
    const { h, admin } = await setup({ daily_run_seconds: 1 });
    await h.ok(admin, "USE WAREHOUSE wh");
    const engine = h.engine("WH");
    h.link("WH").failEvent = "ready";
    expect((await h.sql(admin, SELECT)).status).not.toBe(200);
    expect(engine.running).toBe(true);
    const state = async () => {
      const r = await h.ok(admin, "SHOW WAREHOUSES LIKE 'WH'");
      const body = (await r.json()) as { columns: { name: string }[]; rows: unknown[][] };
      return body.rows[0]?.[body.columns.findIndex((c) => c.name === "state")];
    };
    expect(await state()).toBe("RESUMING");
    h.gates.get("WH")?.dispose();
    h.gates.delete("WH");
    h.link("WH").failEvent = undefined;
    await new Promise((r) => setTimeout(r, 1_100));
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
    await eventually(() => !engine.running);
    expect(await state()).toBe("SUSPENDED");
  });

  it("使い切って止め損ねた（SUSPENDING の）まま門が作り直されても、クエリで起動し直さずに止める", async () => {
    const { h, admin } = await setup({ daily_run_seconds: 1 });
    await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = 0");
    const engine = h.engine("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    engine.failStop = new Error("destroy failed");
    await new Promise((r) => setTimeout(r, 1_100));
    await h.gate("WH").alarm().catch(() => undefined);
    const state = async () => {
      const r = await h.ok(admin, "SHOW WAREHOUSES LIKE 'WH'");
      const body = (await r.json()) as { columns: { name: string }[]; rows: unknown[][] };
      return body.rows[0]?.[body.columns.findIndex((c) => c.name === "state")];
    };
    expect(await state()).toBe("SUSPENDING");
    expect(engine.running).toBe(true);
    h.gates.get("WH")?.dispose();
    h.gates.delete("WH");
    engine.failStop = undefined;
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
    await eventually(() => !engine.running);
    expect(await state()).toBe("SUSPENDED");
  });

  it("使い切った後に門が作り直され、alarmより先にクエリが来ても、確かめ直して実体を止める", async () => {
    const { h, admin } = await setup({ daily_run_seconds: 1 });
    await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = 0");
    const engine = h.engine("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    h.gates.get("WH")?.dispose();
    h.gates.delete("WH");
    await new Promise((r) => setTimeout(r, 1_100));
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
    await eventually(() => !engine.running);
  });
});

describe("知らせ直しの予定", () => {
  it("保存量を知らせられなくても、1日の実行時間を確かめ直す時刻を遅らせない", async () => {
    const { h, admin } = await setup({ daily_run_seconds: 2 });
    await h.ok(admin, "CREATE DATABASE sales");
    await h.ok(admin, "CREATE SCHEMA sales.raw");
    await h.ok(admin, "CREATE TABLE sales.raw.t (x INT)");
    const engine = h.engine("WH");
    // 実行中の文を残す（自動停止の予定はなく、確かめ直しの予定だけがある）。
    const hold = deferred();
    engine.execHold = hold.promise;
    const running = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    engine.execHold = undefined;
    // 保存量の知らせが届かない（少し後に知らせ直す予定を入れる）。
    engine.addedBytes = 10;
    h.link("WH").usageHang = true;
    expect((await h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (1)")).status).toBe(200);
    h.link("WH").usageHang = false;
    engine.addedBytes = 0;
    await new Promise((r) => setTimeout(r, 2_300));
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
    hold.resolve();
    expect(await drain(running)).toBe(200);
  });

  it("確かめ直す時刻にアカウントが答えなくても、すぐに呼び直し続けない", async () => {
    // 1日の実行時間が1秒なら、1秒後に確かめ直す。その時刻にアカウントが答えなければ、30秒（の単位）後にやり直す。
    const { h, admin } = await setup({ daily_run_seconds: 1 });
    await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = 0");
    const link = h.link("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    link.down = true;
    const before = link.warehouseCalls;
    await new Promise((r) => setTimeout(r, 1_500));
    expect(link.warehouseCalls - before).toBeGreaterThanOrEqual(1);
    expect(link.warehouseCalls - before).toBeLessThanOrEqual(2);
    link.down = false;
    h.gates.get("WH")?.dispose();
  });
});

describe("保存量", () => {
  it("コミットが書いたバイト数を足し、上限に達したら書き込みを止める（読み取りは続ける）", async () => {
    const { h, admin } = await setup({ storage_bytes: 100 });
    await h.ok(admin, "CREATE DATABASE sales");
    await h.ok(admin, "CREATE SCHEMA sales.raw");
    await h.ok(admin, "CREATE TABLE sales.raw.t (x INT)");
    const engine = h.engine("WH");
    engine.addedBytes = 60;
    expect((await h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (1)")).status).toBe(200);
    expect((await h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (2)")).status).toBe(200);
    expect((await limitsRows(h, admin)).storage).toEqual([100, 120]);
    engine.addedBytes = 0;
    const sent = engine.received.length;
    expect(await errorCode(await h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (3)"))).toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(engine.received.length).toBe(sent);
    expect((await h.sql(admin, "SELECT x FROM sales.raw.t")).status).toBe(200);
  });

  it("同時に終わった書き込みの保存量を二度足さない", async () => {
    const { h, admin } = await setup({});
    await h.ok(admin, "CREATE DATABASE sales");
    await h.ok(admin, "CREATE SCHEMA sales.raw");
    await h.ok(admin, "CREATE TABLE sales.raw.t (x INT)");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    h.engine("WH").addedBytes = 10;
    const hold = deferred();
    h.link("WH").storageHold = hold.promise;
    const writes = [
      h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (1)"),
      h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (2)"),
    ];
    await eventually(() => h.engine("WH").received.length >= 3);
    await new Promise((r) => setTimeout(r, 10));
    hold.resolve();
    expect(await Promise.all(writes.map((w) => drain(w)))).toEqual([200, 200]);
    expect((await limitsRows(h, admin)).storage).toEqual([null, 20]);
  });

  it("足せなかった保存量は覚えておき、alarmで足し直す", async () => {
    const { h, admin } = await setup({ storage_bytes: 100 });
    await h.ok(admin, "CREATE DATABASE sales");
    await h.ok(admin, "CREATE SCHEMA sales.raw");
    await h.ok(admin, "CREATE TABLE sales.raw.t (x INT)");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    const engine = h.engine("WH");
    engine.addedBytes = 120;
    h.link("WH").usageHang = true;
    expect((await h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (1)")).status).toBe(200);
    h.link("WH").usageHang = false;
    engine.addedBytes = 0;
    expect((await limitsRows(h, admin)).storage).toEqual([100, 0]);
    await h.gate("WH").alarm();
    expect((await limitsRows(h, admin)).storage).toEqual([100, 120]);
    expect(await errorCode(await h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (2)"))).toBe("RESOURCE_LIMIT_EXCEEDED");
  });

  it("保存量の知らせに答えなくても、待ち続けずにコミット済みの文の結果を返す", async () => {
    const { h, admin } = await setup({ storage_bytes: 100 });
    await h.ok(admin, "CREATE DATABASE sales");
    await h.ok(admin, "CREATE SCHEMA sales.raw");
    await h.ok(admin, "CREATE TABLE sales.raw.t (x INT)");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    h.engine("WH").addedBytes = 10;
    h.link("WH").usageHang = true;
    expect((await h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (1)")).status).toBe(200);
  });
});
