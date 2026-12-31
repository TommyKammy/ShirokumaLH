// 段階0の計画07のローカルの受け入れ条件（契約テスト）。
// REVOKEが成功を返した後に始まる文は、Containerに届く前に拒否される（ADR-0001 §3、仕様書 §4.3の13）。
import { describe, expect, it } from "vitest";
import { Harness, deferred, errorCode, standardSetup } from "./harness";

const SELECT = "SELECT id FROM orders";
const REVOKE_SELECT = "REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE analyst";

describe("権限の一貫性（計画07）", () => {
  it("REVOKEが成功を返した直後に始めた文は、Containerに届く前に拒否される", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    expect((await h.sql(alice, SELECT)).status).toBe(200);
    expect(h.engine("WH").received).toHaveLength(1);
    await h.ok(admin, REVOKE_SELECT);
    const res = await h.sql(alice, SELECT);
    expect(res.status).toBeGreaterThanOrEqual(400);
    expect(["INSUFFICIENT_PRIVILEGES", "OBJECT_NOT_FOUND"]).toContain(await errorCode(res));
    expect(h.engine("WH").received).toHaveLength(1);
  });

  it.each([false,true])("キュー後の権限再確認 local=%s", async (local) => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    await h.ok(admin, "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 1");
    const link = h.link("WH");
    const pages = link.pages;
    if (local) {
      Object.assign(link, { localReader: { call: h.account.localRead.bind(h.account) } });
    }
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const first = h.sql(alice, SELECT);
    await until(() => engine.received.length === 1);
    // 2本目は枠を待つ（キュー）。
    const second = h.sql(alice, SELECT);
    await tick();
    await h.ok(admin, REVOKE_SELECT);
    hold.resolve();
    expect((await first).status).toBe(200);
    expect(await errorCode(await second)).toMatch(/INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND/);
    if (local) expect(link.pages).toBe(pages);
    expect(engine.received).toHaveLength(1);
  });

  it("Time Travel の時刻と権限はキューを出た後に確定する", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    await h.ok(admin, "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 1");
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const first = h.sql(alice, SELECT);
    await until(() => engine.received.length === 1);
    const second = h.sql(alice, SELECT + " AT(OFFSET => 0)");
    await tick();
    await h.ok(admin, "ALTER TABLE sales.raw.orders SET DATA_RETENTION_TIME_IN_DAYS = 2");
    const release = Date.now();
    hold.resolve();
    expect((await first).status).toBe(200);
    expect((await second).status).toBe(200);
    const { history } = engine.received[1]!.bindings[0] as { history: {started_ms: number; earliest_ms: number} };
    expect(history.started_ms).toBeGreaterThanOrEqual(release);
    expect(history.started_ms - history.earliest_ms).toBe(2 * 86400000);
  });

  it("Containerの起動を待っている文は、起動の後の版で判定される", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const engine = h.engine("WH");
    const starting = deferred();
    engine.startHold = starting.promise;
    const pending = h.sql(alice, SELECT);
    await until(() => engine.ensures === 1);
    await h.ok(admin, REVOKE_SELECT);
    starting.resolve();
    expect(await errorCode(await pending)).toMatch(/INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND/);
    expect(engine.received).toHaveLength(0);
  });

  it("別のウェアハウスの文も、取り消しの後の版で判定される", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    // WH2の写しを先に作っておく（取り消し前の版で追いついた状態）。
    await h.ok(alice, "USE WAREHOUSE wh2");
    expect((await h.sql(alice, SELECT)).status).toBe(200);
    const before = h.gate("WH2").replicaVersion();
    await h.ok(admin, REVOKE_SELECT);
    const res = await h.sql(alice, SELECT);
    expect(await errorCode(res)).toMatch(/INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND/);
    expect(h.gate("WH2").replicaVersion()).toBeGreaterThan(before);
    expect(h.engine("WH2").received).toHaveLength(1);
    expect(h.engine("WH").received).toHaveLength(0);
  });

  it("ウェアハウスのUSAGEを取り消すと、そのウェアハウスの文は拒否される", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    expect((await h.sql(alice, SELECT)).status).toBe(200);
    await h.ok(admin, "REVOKE USAGE ON WAREHOUSE wh FROM ROLE analyst");
    const res = await h.sql(alice, SELECT);
    expect(res.status).toBeGreaterThanOrEqual(400);
    expect(h.engine("WH").received).toHaveLength(1);
  });

  it("既存のセッションの文は、主ロールの取り消しを次の文から反映する", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    expect((await h.sql(alice, SELECT)).status).toBe(200);
    await h.ok(admin, "REVOKE ROLE analyst FROM USER alice");
    // 主ロールが取り消されたセッションの文は OBJECT_NOT_FOUND（仕様書 §4.4「取り消されたロール」）。
    expect(await errorCode(await h.sql(alice, SELECT))).toBe("OBJECT_NOT_FOUND");
    expect(h.engine("WH").received).toHaveLength(1);
  });

  it("ポリシーの変更は、次の文の束縛に入る", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    expect((await h.sql(alice, "SELECT email FROM orders")).status).toBe(200);
    expect(h.engine("WH").received[0]!.bindings[0]).toMatchObject({ policies: null });
    await h.all(
      admin,
      `USE SCHEMA sales.raw;
       CREATE MASKING POLICY hide AS (v VARCHAR) RETURNS VARCHAR -> '***';
       ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY hide`,
    );
    expect((await h.sql(alice, "SELECT email FROM orders")).status).toBe(200);
    expect(h.engine("WH").received[1]!.bindings[0]).toMatchObject({
      policies: { masks: [{ policy: "SALES.RAW.HIDE", column: "EMAIL" }] },
    });
  });

  it("権限の正本と通信できなければ拒否する（古い写しで許可しない）", async () => {
    const h = new Harness();
    const { alice } = await standardSetup(h);
    expect((await h.sql(alice, SELECT)).status).toBe(200);
    h.link("WH").down = true;
    const res = await h.sql(alice, SELECT);
    expect(res.status).toBe(503);
    expect(await errorCode(res)).toBe("AUTHORIZATION_UNAVAILABLE");
    // 応答がない場合も、時間で打ち切って拒否する。
    h.link("WH").down = false;
    h.link("WH").hang = true;
    expect(await errorCode(await h.sql(alice, SELECT))).toBe("AUTHORIZATION_UNAVAILABLE");
    expect(h.engine("WH").received).toHaveLength(1);
    // 戻れば、また実行できる。
    h.link("WH").hang = false;
    expect((await h.sql(alice, SELECT)).status).toBe(200);
  });

  it("SHOW TABLES・CREATE ROLE・GRANT ではウェアハウスを起こさない", async () => {
    const h = new Harness();
    const admin = await h.open("ADMIN");
    await h.all(admin, "USE ROLE ACCOUNTADMIN; CREATE DATABASE d; CREATE SCHEMA d.s");
    const show = await h.ok(admin, "SHOW TABLES IN SCHEMA d.s");
    expect(show.headers.get("x-shirokuma-route")).toBe("control");
    await h.ok(admin, "CREATE ROLE reader");
    await h.ok(admin, "GRANT USAGE ON DATABASE d TO ROLE reader");
    await h.ok(admin, "SHOW GRANTS TO ROLE reader");
    expect(h.warehouseCalls).toBe(0);
    expect(h.engines.size).toBe(0);
  });

  it("SHOWは1つの版で答える（応答の版は、その時点の権限の版）", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const res = await h.ok(admin, "SHOW TABLES IN SCHEMA sales.raw");
    const body = (await res.json()) as { version: number; rows: unknown[][] };
    expect(body.version).toBe(h.log.head());
    expect(body.rows.map((r) => r[1])).toEqual(["ORDERS", "REGIONS"]);
  });

  it("取得中に版が進んだら取り直し、対象とマッピングテーブルを同じ版で束縛する", async () => {
    const h = new Harness({ gate: { pageSize: 1 } });
    const { admin, alice } = await standardSetup(h);
    await h.all(
      admin,
      `USE SCHEMA sales.raw;
       CREATE ROW ACCESS POLICY by_region AS (r VARCHAR) RETURNS BOOLEAN ->
         EXISTS (SELECT 1 FROM sales.raw.regions m WHERE m.region = r AND m.role_name = CURRENT_ROLE())`,
    );
    // 写しが1件ずつ追いついている途中で、行アクセスポリシーを付ける。
    let injected = false;
    const link = h.link("WH");
    link.beforeReply = (page) => {
      if (page === 3 && !injected) {
        injected = true;
        void h.account.execute(adminKey, "ALTER TABLE orders ADD ROW ACCESS POLICY by_region ON (region)");
      }
    };
    const adminKey = await keyOf(admin);
    const res = await h.sql(alice, SELECT);
    expect(res.status).toBe(200);
    expect(injected).toBe(true);
    expect(h.gate("WH").replicaVersion()).toBe(h.log.head());
    const binding = h.engine("WH").received[0]!.bindings[0] as {
      policies: { row_access: { policy: string }; mapping: { name: string }[] };
    };
    expect(binding.policies.row_access.policy).toBe("SALES.RAW.BY_REGION");
    expect(binding.policies.mapping.map((m) => m.name)).toEqual(["SALES.RAW.REGIONS"]);
  });

  it("待っている文はまとめて1回の照合で判定する", async () => {
    const h = new Harness({ gate: { maxConcurrent: 8 } });
    const { alice } = await standardSetup(h);
    await h.ok(alice, SELECT);
    const before = h.gate("WH").syncs;
    const engine = h.engine("WH");
    const ensures = engine.ensures;
    // 1本目の照合を待たせている間に、残りの5本が門に着く。
    const hold = deferred();
    h.link("WH").hold = hold.promise;
    const pending = Array.from({ length: 6 }, () => h.sql(alice, SELECT));
    await until(() => engine.ensures === ensures + 6);
    h.link("WH").hold = undefined;
    hold.resolve();
    const results = await Promise.all(pending);
    expect(results.every((r) => r.status === 200)).toBe(true);
    expect(h.gate("WH").syncs - before).toBeLessThanOrEqual(2);
  });

  it("Account DOを作り直しても、記録から同じ状態に戻る", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const version = h.log.head();
    h.restartAccount();
    expect(h.account.version()).toBe(version);
    expect((await h.sql(alice, SELECT)).status).toBe(200);
    await h.ok(admin, REVOKE_SELECT);
    expect((await h.sql(alice, SELECT)).status).toBeGreaterThanOrEqual(400);
  });

  it("CREATE TABLE は、Iceberg側を作ってから公開する", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const n = h.created.length;
    await h.ok(admin, "CREATE TABLE sales.raw.later (x INT)");
    expect(h.created).toHaveLength(n + 1);
    expect(h.created[n]).toMatchObject({ namespace: expect.stringMatching(/^d_/), physical: expect.stringMatching(/^t_/) });
    const show = (await (await h.ok(admin, "SHOW TABLES IN SCHEMA sales.raw")).json()) as { rows: unknown[][] };
    expect(show.rows.map((r) => r[1])).toContain("LATER");
  });

  it("ウェアハウスを使えないセッションの CREATE TABLE では、Containerを起こさず公開もしない", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    await h.ok(admin, "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst");
    await h.ok(alice, "CREATE TABLE sales.raw.mine (x INT)");
    expect(h.createdOn.at(-1)).toBe(h.id("WH"));
    await h.ok(admin, "REVOKE USAGE ON WAREHOUSE wh FROM ROLE analyst");
    const n = h.created.length;
    const res = await h.sql(alice, "CREATE TABLE sales.raw.denied (x INT)");
    expect(await errorCode(res)).toBe("NO_CURRENT_WAREHOUSE");
    expect(h.created).toHaveLength(n);
    const show = (await (await h.ok(admin, "SHOW TABLES IN SCHEMA sales.raw")).json()) as { rows: unknown[][] };
    expect(show.rows.map((r) => r[1])).not.toContain("DENIED");
  });

  it("構文の誤りはエッジで断り、DOに送らない", async () => {
    const h = new Harness();
    const admin = await h.open("ADMIN");
    const before = h.log.head();
    const res = await h.sql(admin, "SELEC 1");
    expect(res.status).toBe(400);
    expect(await errorCode(res)).toBe("SYNTAX_ERROR");
    expect(h.warehouseCalls).toBe(0);
    expect(h.log.head()).toBe(before);
  });

  it("測定用の経路(2)は、照合と認可の確定まで行い、エンジンには送らない", async () => {
    const h = new Harness();
    const { alice } = await standardSetup(h);
    const probe = (check: boolean) =>
      h.app.request("/v1/dev/authz-probe", {
        method: "POST",
        headers: { authorization: `Bearer ${alice}` },
        body: JSON.stringify({ path: 2, check, sql: SELECT, warehouse_id: h.id("WH") }),
      });
    expect(await (await probe(true)).json()).toEqual({ version: h.log.head() });
    expect((await probe(false)).status).toBe(200);
    expect(h.engines.get(h.id("WH"))?.received ?? []).toHaveLength(0);
  });

  it("知らないセッションや、ウェアハウスを使えないセッションの文では、Containerを起こさない", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    expect((await h.sql(alice, SELECT)).status).toBe(200);
    const wh = h.engine("WH");
    wh.running = false;
    const starts = wh.starts;
    // 作り話のトークン（知らせたウェアハウスを使う経路）。
    const forged = await h.sql("not-a-session", SELECT, "WH");
    expect(await errorCode(forged)).toBe("OBJECT_NOT_FOUND");
    // 権限のない利用者（ウェアハウスを選べない）。
    await h.createUser(admin, "BOB");
    const bob = await h.open("BOB");
    expect((await h.sql(bob, SELECT, "WH")).status).toBeGreaterThanOrEqual(400);
    // 冷えた（写しのない）ウェアハウスのDOでも同じ。
    const cold = await h.sql("not-a-session", SELECT, "WH2");
    expect(cold.status).toBeGreaterThanOrEqual(400);
    expect(wh.starts).toBe(starts);
    expect(h.engines.get(h.id("WH2"))?.ensures ?? 0).toBe(0);
  });

  it("エッジがAccount DOにウェアハウスを聞けなければ、時間で打ち切って拒否する", async () => {
    const h = new Harness();
    const { alice } = await standardSetup(h);
    h.accountFault = "hang";
    const hung = await h.sql(alice, SELECT);
    expect(hung.status).toBe(503);
    expect(await errorCode(hung)).toBe("AUTHORIZATION_UNAVAILABLE");
    h.accountFault = "down";
    expect(await errorCode(await h.sql(alice, SELECT))).toBe("AUTHORIZATION_UNAVAILABLE");
    expect(h.warehouseCalls).toBe(0);
  });

  it("日本語のウェアハウス名もヘッダーで運べる", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const created = await h.ok(admin, 'CREATE WAREHOUSE "倉庫"');
    expect(decodeURIComponent(created.headers.get("x-shirokuma-warehouse") ?? "")).toBe("倉庫");
    // ウェアハウスのDOを引くオブジェクトIDも、本文とヘッダーで知らせる。
    const id = h.id("倉庫");
    expect(created.headers.get("x-shirokuma-warehouse-id")).toBe(id);
    expect(((await created.json()) as { warehouse_id: string }).warehouse_id).toBe(id);
    await h.ok(admin, 'GRANT USAGE ON WAREHOUSE "倉庫" TO ROLE analyst');
    // WHの写しを作ってから、ALICEのセッションを「倉庫」に移す。
    expect((await h.sql(alice, SELECT)).status).toBe(200);
    await h.ok(alice, 'USE WAREHOUSE "倉庫"');
    // 古い知らせ（WH）で送ると、WHのDOが「倉庫」へ送り直させる（送り直し先の名前はヘッダーで運ぶ）。
    const res = await h.sql(alice, SELECT, "WH");
    expect(res.status).toBe(200);
    expect(h.engine("倉庫").received).toHaveLength(1);
  });

  it("利用者が知らせたウェアハウスが違えば、セッションのウェアハウスへ送り直す", async () => {
    const h = new Harness();
    const { alice } = await standardSetup(h);
    const res = await h.sql(alice, SELECT, "WH2");
    expect(res.status).toBe(200);
    expect(h.engine("WH").received).toHaveLength(1);
    expect(h.engines.get(h.id("WH2"))?.received ?? []).toHaveLength(0);
    // WH2の写しが「ALICEはWHを使う」と知っていれば、古い知らせでもWH2のContainerを起こさずに送り直す。
    const { admin } = { admin: await h.open("ADMIN") };
    await h.all(admin, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh2");
    expect((await h.sql(admin, "SELECT 1")).status).toBe(200);
    const wh2 = h.engine("WH2");
    wh2.running = false;
    const starts = wh2.starts;
    const before = h.engine("WH").received.length;
    expect((await h.sql(alice, SELECT, "WH2")).status).toBe(200);
    expect(wh2.starts).toBe(starts);
    expect(h.engine("WH").received.length).toBe(before + 1);
    // 応答は、次の文で知らせるセッションのウェアハウスを返す。
    const control = await h.ok(alice, "USE SCHEMA sales.raw");
    expect(((await control.json()) as { warehouse: string }).warehouse).toBe("WH");
  });
});

async function keyOf(token: string): Promise<string> {
  const { sessionKey } = await import("../src/app");
  return sessionKey(token);
}

function tick(): Promise<void> {
  return new Promise((r) => setTimeout(r, 0));
}

async function until(cond: () => boolean): Promise<void> {
  for (let i = 0; i < 200; i++) {
    if (cond()) return;
    await tick();
  }
  throw new Error("timed out");
}

describe("門の状態", () => {
  it("実行中・キューで待っている文があれば、門は使用中", async () => {
    const h = new Harness({ gate: { maxConcurrent: 1 } });
    const { alice } = await standardSetup(h);
    const g = h.gate("WH");
    expect(g.isIdle()).toBe(true);
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const first = h.sql(alice, SELECT);
    await until(() => engine.received.length === 1);
    const second = h.sql(alice, SELECT);
    await tick();
    expect(g.isIdle()).toBe(false);
    hold.resolve();
    await Promise.all([first, second]);
    // 文が終わっても、自動停止の予定がある間は使用中（捨てると、残ったタイマーが2つ目の門と食い違う）。
    expect(g.isIdle()).toBe(false);
    await g.alarm();
    expect(g.isIdle()).toBe(false);
    // 自動停止の時刻が来て止めたら、捨ててよい。
    const h2 = new Harness({ gate: { maxConcurrent: 1, autoSuspendUnitMs: 1 } });
    const s2 = await standardSetup(h2);
    const res = await h2.sql(s2.alice, SELECT);
    expect(res.status).toBe(200);
    // 応答の本文を読み終えるまでは、文がインスタンスを使っている。
    await res.arrayBuffer();
    await until(() => h2.engine("WH").stops === 1);
    await until(() => h2.gate("WH").isIdle());
  });
});
