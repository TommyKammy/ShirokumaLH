// 大きいカタログでの記録の適用と作り直しの時間（参考値。SHIROKUMA_AUTHZ_SCALE=1 のときだけ流す）。
// docs/measurements/07-edge-authz-local.md に記録する。
import { describe, expect, it } from "vitest";
import { Harness } from "./harness";

const run = process.env.SHIROKUMA_AUTHZ_SCALE === "1";

describe.skipIf(!run)("大きいカタログ（計画07の参考値）", () => {
  it("1,000テーブルと2,000件の付与", { timeout: 600_000 }, async () => {
    const h = new Harness();
    const admin = await h.open("ADMIN");
    await h.all(admin, "USE ROLE ACCOUNTADMIN; CREATE WAREHOUSE wh; CREATE DATABASE db; CREATE ROLE r");
    await h.ok(admin, "GRANT USAGE ON DATABASE db TO ROLE r");
    const t0 = performance.now();
    for (let s = 0; s < 10; s++) {
      await h.ok(admin, `CREATE SCHEMA db.s${s}`);
      await h.ok(admin, `GRANT USAGE ON SCHEMA db.s${s} TO ROLE r`);
      for (let t = 0; t < 100; t++) {
        await h.ok(admin, `CREATE TABLE db.s${s}.t${t} (a INT, b VARCHAR)`);
        await h.ok(admin, `GRANT SELECT ON TABLE db.s${s}.t${t} TO ROLE r`);
      }
    }
    const build = performance.now() - t0;
    const entries = h.log.head();

    // 1回の変更（GRANTとREVOKE）の時間。
    const times: number[] = [];
    for (let i = 0; i < 50; i++) {
      const a = performance.now();
      await h.ok(admin, `REVOKE SELECT ON TABLE db.s9.t${i} FROM ROLE r`);
      await h.ok(admin, `GRANT SELECT ON TABLE db.s9.t${i} TO ROLE r`);
      times.push((performance.now() - a) / 2);
    }
    times.sort((x, y) => x - y);

    // Account DOの作り直し（記録をすべて適用し直す）。
    h.restartAccount();
    const r0 = performance.now();
    h.account.version();
    const replay = performance.now() - r0;

    // 新しいウェアハウスのDOの写しが最初に追いつく時間（最初の文）。
    await h.ok(admin, "USE WAREHOUSE wh");
    const w0 = performance.now();
    await h.ok(admin, "SELECT a FROM db.s9.t99");
    const firstStatement = performance.now() - w0;
    const w1 = performance.now();
    await h.ok(admin, "SELECT a FROM db.s9.t99");
    const warm = performance.now() - w1;

    console.log(
      JSON.stringify(
        {
          entries,
          build_ms: Math.round(build),
          change_p50_ms: times[25]!.toFixed(2),
          change_max_ms: times[times.length - 1]!.toFixed(2),
          replay_ms: Math.round(replay),
          first_statement_on_new_warehouse_ms: Math.round(firstStatement),
          warm_statement_ms: warm.toFixed(2),
        },
        null,
        2,
      ),
    );
    expect(h.account.version()).toBe(h.log.head());
  });
});
