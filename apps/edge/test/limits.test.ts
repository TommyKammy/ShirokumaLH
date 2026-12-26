// 費用の上限（計画1A-03のステップ4。仕様書 §6.4）。同時に動くインスタンスの数・1日の実行時間・保存量。上限は
// デプロイの設定（limitsFromEnv）からアカウントに記録し、門が起動の前に許可を求める。
import { describe, expect, it, vi } from "vitest";
import { limitsFromEnv, NO_LIMITS } from "../src/account/service";
import type { Limits } from "../src/core/types";
import { sessionKey } from "../src/app";
import { gateResponse } from "../src/wire";
import { Harness, type HarnessOptions, deferred, errorCode } from "./harness";

const SELECT = "SELECT 1";

async function eventually(cond: () => boolean | Promise<boolean>, ms = 3_000): Promise<void> {
  const until = Date.now() + ms;
  while (!(await cond())) {
    if (Date.now() > until) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
}

async function setup(limits: Partial<Limits>, insert?: HarnessOptions["insert"]) {
  const h = new Harness({ ...(insert && { insert }), reconcile: true, limits: { ...NO_LIMITS, ...limits } });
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

  it("改名の後も同じ門と実体のまま数える（2つ目を起動しない）", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const running = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh RENAME TO wh2");
    engine.execHold = undefined;
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(h.engine("WH2")).toBe(engine);
    expect(engine.starts).toBe(1);
    hold.resolve();
    expect(await drain(running)).toBe(200);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
  });

  it("CREATE OR REPLACE は別の実体。前の実体が文のために動いている間は、新しい実体を数に入れて断る", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    const old = h.engine("WH");
    const hold = deferred();
    old.execHold = hold.promise;
    const running = h.sql(admin, SELECT);
    await eventually(() => old.received.length === 1);
    const before = h.link("WH").usageCalls.length;
    await h.ok(admin, "CREATE OR REPLACE WAREHOUSE wh");
    await h.ok(admin, "USE WAREHOUSE wh");
    const engine = h.engine("WH");
    expect(engine).not.toBe(old);
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(engine.starts).toBe(0);
    hold.resolve();
    expect(await drain(running)).toBe(200);
    // 前の実体は、文が終わってから前のIDの門が止める。
    await eventually(() => !old.running);
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
    // 付け替え（replaces）はしない。
    expect(h.link("WH").usageCalls.slice(before).filter((c) => c.includes(" replaces "))).toEqual([]);
  });

  it("削除したウェアハウスを止め直す門が作り直されても（記録の名前を忘れても）、門とサイズで稼働を閉じる", async () => {
    const { h, admin } = await setup({ max_instances: 1 });
    const id = h.id("WH");
    const engine = h.engine(id);
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    engine.failStop = new Error("destroy failed");
    await h.ok(admin, "DROP WAREHOUSE wh");
    expect(engine.running).toBe(true);
    // DOの追い出し（記録した稼働の名前を忘れる）。止め直しは、作り直された門のalarmで。
    h.evict(id);
    engine.failStop = undefined;
    await h.gate(id).alarm();
    await eventually(() => !engine.running);
    await eventually(async () => (await limitsRows(h, admin)).running_instances?.[1] === 0);
    expect(h.link(id).usageCalls).toContain(`stop gate ${id} XSMALL`);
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
    const id = h.id("WH");
    const engine = h.engine(id);
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    h.link(id).failInstanceStop = true;
    await h.ok(admin, "DROP WAREHOUSE wh");
    await eventually(() => !engine.running);
    expect((await limitsRows(h, admin)).running_instances).toEqual([1, 1]);
    h.link(id).failInstanceStop = false;
    await h.gate(id).alarm();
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
    vi.useFakeTimers();
    try {
      const { h, admin } = await setup({ daily_run_seconds: 1 });
      const engine = h.engine("WH");
      const hold = deferred();
      engine.execHold = hold.promise;
      const running = h.sql(admin, SELECT);
      const until = async (cond: () => boolean | Promise<boolean>) => {
        for (let i = 0; i < 100; i++) {
          if (await cond()) return;
          await vi.advanceTimersByTimeAsync(0);
        }
        throw new Error("timed out");
      };
      await until(() => engine.received.length === 1);
      const id = h.account.warehouseId("WH")!;
      // 使い切る時刻（1秒）の直前までは続けてよい。時刻になると、実行中の文を待つ SUSPENDING になる。
      expect(h.account.warehouse(id)?.state).toBe("STARTED");
      await vi.advanceTimersByTimeAsync(999);
      expect(h.account.warehouse(id)?.state).toBe("STARTED");
      await vi.advanceTimersByTimeAsync(1);
      await until(() => h.account.warehouse(id)?.state === "SUSPENDING");
      expect(engine.running).toBe(true);
      expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
      expect(engine.received.length).toBe(1);
      hold.resolve();
      expect((await running).status).toBe(200);
      await until(() => !engine.running);
      expect(h.link("WH").usageCalls).toContain("renew");
      const res = await h.sql(admin, SELECT);
      expect(await errorCode(res)).toBe("RESOURCE_LIMIT_EXCEEDED");
      expect(engine.starts).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("門が作り直された後（確かめ直す時刻を忘れた）も、alarmで確かめ直して止める", async () => {
    const { h, admin } = await setup({ daily_run_seconds: 1 });
    await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = 0");
    const engine = h.engine("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    // DOの追い出し（メモリの予定は消え、DOのalarmだけが残る）。
    h.evict("WH");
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
    h.evict("WH");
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
    h.evict("WH");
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
    h.evict("WH");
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
    h.evict("WH");
    await new Promise((r) => setTimeout(r, 1_100));
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
    await eventually(() => !engine.running);
  });
});

// 通常の INSERT は操作台帳で加算する。ここでは門がエンジンの追加バイト数を
// 受け取り、アカウントへの通知に失敗した場合の再送を直接検査する。
async function gateWrite(h: Harness, token: string, sql: string) {
  return gateResponse(await h.gate("WH").submit(await sessionKey(token), sql, false));
}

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
    expect((await gateWrite(h, admin, "INSERT INTO sales.raw.t (x) VALUES (1)")).status).toBe(200);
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
    h.evict("WH");
  });
});

describe("保存量", () => {
  it("コミットが書いたバイト数を足し、上限に達したら書き込みを止める（読み取りは続ける）", async () => {
    let snapshot = 0;
    let inspections = 0;
    const { h, admin } = await setup({ storage_bytes: 100 }, {
      async insertStep(_wh, req) {
        if (req.stage === "inspect") {
          inspections++;
          return JSON.stringify({ ...req, schema_id: 0, snapshot_id: snapshot ? String(snapshot) : null,
            table_uuid: "fixture", prefixes: ["fixture/data"] });
        }
        if (req.stage === "prepare") {
          const marker = "shirokuma.op." + req.operation.replaceAll("-", "") + ".0";
          return JSON.stringify({ rows: "1", body: JSON.stringify({ updates: [{ snapshot: {
            "snapshot-id": snapshot + 1, "parent-snapshot-id": snapshot || null, "schema-id": 0,
            "timestamp-ms": Date.now(), summary: { [marker]: "insert", "added-files-size": "60" },
          } }] }) });
        }
        return JSON.stringify({ kind: "committed", version: { table_uuid: "fixture", schema_id: 0, snapshot_id: ++snapshot } });
      },
      async reconcileData() { throw new Error("Unexpected reconciliation"); },
    });
    await h.ok(admin, "CREATE DATABASE sales");
    await h.ok(admin, "CREATE SCHEMA sales.raw");
    await h.ok(admin, "CREATE TABLE sales.raw.t (x INT)");
    for (const id of [1, 2]) {
      const response = await h.ok(admin, `INSERT INTO sales.raw.t (x) VALUES (${id})`);
      const operation = response.headers.get("x-shirokuma-operation-id");
      expect(operation).toBeTruthy();
      expect(h.log.entries).toContainEqual(expect.objectContaining({
        type: "admit_insert", operation, query_id: response.headers.get("x-shirokuma-query-id"),
      }));
    }
    expect((await limitsRows(h, admin)).storage).toEqual([100, 120]);
    expect(await errorCode(await h.sql(admin, "INSERT INTO sales.raw.t (x) VALUES (3)"))).toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(inspections).toBe(2);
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
      gateWrite(h, admin, "INSERT INTO sales.raw.t (x) VALUES (1)"),
      gateWrite(h, admin, "INSERT INTO sales.raw.t (x) VALUES (2)"),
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
    expect((await gateWrite(h, admin, "INSERT INTO sales.raw.t (x) VALUES (1)")).status).toBe(200);
    h.link("WH").usageHang = false;
    engine.addedBytes = 0;
    expect((await limitsRows(h, admin)).storage).toEqual([100, 0]);
    await h.gate("WH").alarm();
    expect((await limitsRows(h, admin)).storage).toEqual([100, 120]);
    await expect(gateWrite(h, admin, "INSERT INTO sales.raw.t (x) VALUES (2)")).rejects.toMatchObject({ code: "RESOURCE_LIMIT_EXCEEDED" });
  });

  it("保存量の知らせに答えなくても、待ち続けずにコミット済みの文の結果を返す", async () => {
    const { h, admin } = await setup({ storage_bytes: 100 });
    await h.ok(admin, "CREATE DATABASE sales");
    await h.ok(admin, "CREATE SCHEMA sales.raw");
    await h.ok(admin, "CREATE TABLE sales.raw.t (x INT)");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    h.engine("WH").addedBytes = 10;
    h.link("WH").usageHang = true;
    expect((await gateWrite(h, admin, "INSERT INTO sales.raw.t (x) VALUES (1)")).status).toBe(200);
  });
});
