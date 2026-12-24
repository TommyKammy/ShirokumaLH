// 手動のテーブル保守（仕様書 §9.6、2-09）のブラックボックス契約試験。
// scripts/gc-contracts.sh の既定の試験（Workers と native の両方）から gc-contract.mjs 経由で呼ばれる。
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { setTimeout as sleep } from "node:timers/promises";
import { tableFromIPC } from "apache-arrow";

function operationId() {
  const bytes = randomBytes(16);
  bytes.writeUIntBE(Date.now(), 0, 6);
  bytes[6] = (bytes[6] & 0x0f) | 0x70;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = bytes.toString("hex");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export async function maintenanceContract({ origin, token, schema }) {
  const headers = {
    origin,
    authorization: "Bearer " + token,
    "content-type": "application/json",
  };

  async function request(sql, op) {
    const body = { sql };
    if (op !== undefined) body.operation_id = op;
    for (let attempt = 0; ; attempt++) {
      const res = await fetch(origin + "/v1/sql", {
        method: "POST",
        headers,
        body: JSON.stringify(body),
      });
      if (res.ok) return res;
      const text = await res.text();
      let payload = {};
      try {
        payload = JSON.parse(text);
      } catch {
        // Opaque proxy failure.
      }
      const code =
        typeof payload.code === "string"
          ? payload.code
          : typeof payload.error?.code === "string"
            ? payload.error.code
            : "";
      const message =
        typeof payload.message === "string"
          ? payload.message
          : typeof payload.error?.message === "string"
            ? payload.error.message
            : text;
      // GC is enabled in the default gc-contracts.sh run. Retry only the
      // catalog publication fence, as the other stage-2 contracts do.
      if (
        res.status === 409 &&
        code === "CATALOG_VERSION_CHANGED" &&
        /GC publication fence active/.test(message) &&
        attempt < 40
      ) {
        await sleep(100);
        continue;
      }
      const error = new Error(`${sql} -> HTTP ${res.status}${code ? " " + code : ""}`);
      error.status = res.status;
      error.code = code;
      throw error;
    }
  }

  async function run(sql, op) {
    const res = await request(sql, op);
    const queryId = res.headers.get("x-shirokuma-query-id") ?? undefined;
    const operation = res.headers.get("x-shirokuma-operation-id") ?? undefined;
    const type = res.headers.get("content-type") ?? "";
    if (type.includes("application/json")) {
      const body = await res.json();
      return {
        rows: body.rows ?? [],
        queryId: body.query ?? queryId,
        operation: body.operation ?? operation,
      };
    }
    const table = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
    const rows = Array.from({ length: table.numRows }, (_, i) =>
      table.schema.fields.map((_, j) => {
        const value = table.getChildAt(j)?.get(i);
        return typeof value === "bigint" ? Number(value) : value;
      }),
    );
    return { rows, queryId, operation };
  }

  async function rejected(label, sql, op, expectedCode, expectedStatus) {
    let result;
    try {
      result = await run(sql, op);
    } catch (error) {
      if (expectedStatus !== undefined) {
        assert.equal(error.status, expectedStatus, `${label}: expected HTTP ${expectedStatus}`);
      } else {
        assert.ok(
          error.status >= 400 && error.status < 500,
          `${label}: expected a 4xx client error, got ${error.status}`,
        );
      }
      assert.ok(typeof error.code === "string" && error.code.length > 0, `${label}: missing error code`);
      assert.notEqual(error.code, "INTERNAL_ERROR", `${label}: internal error code`);
      if (expectedCode !== undefined) {
        assert.equal(error.code, expectedCode, `${label}: unexpected error code`);
      }
      return error;
    }
    throw new Error(`${label}: expected rejection but succeeded: ${JSON.stringify(result.rows)}`);
  }

  async function snapshots(table) {
    const full = `${schema}.${table}`;
    const { rows } = await run(
      `SELECT QUERY_ID, OPERATION FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('${full}'))`,
    );
    return rows.map((row) => `${row[0]}|${row[1]}`).sort();
  }

  async function maintain(table, sql, op) {
    const before = await snapshots(table);
    const result = await run(sql, op);
    const after = await snapshots(table);
    assert.equal(after.length, before.length + 1, `${sql} must publish exactly one snapshot`);
    for (const snapshot of before) {
      assert.ok(after.includes(snapshot), `${sql} must retain earlier snapshots`);
    }
    return { result, after };
  }

  async function replay(table, sql, op, expected) {
    assert.deepEqual(await snapshots(table), expected, `snapshots changed before replaying ${sql}`);
    const result = await run(sql, op);
    assert.deepEqual(
      await snapshots(table),
      expected,
      `replaying ${sql} must not publish another snapshot`,
    );
    return result;
  }

  async function checks() {
    // 1. 複数ファイルの表、保守前の CLONE と Stream、AT(STATEMENT) 用の挿入。
    const T = `${schema}.MAINT_MAIN`;
    const C = `${schema}.MAINT_CLONE`;
    const S = `${schema}.MAINT_STREAM`;
    const initial = [
      [1, "east", 10],
      [2, "west", 20],
      [3, "west", 30],
      [4, "east", 40],
    ];
    const readT = async () => (await run(`SELECT id, region, amount FROM ${T} ORDER BY id`)).rows;
    const readClone = async () => (await run(`SELECT id, region, amount FROM ${C} ORDER BY id`)).rows;
    const readStream = async () =>
      (
        await run(
          `SELECT id, region, amount, METADATA$ACTION, METADATA$ISUPDATE FROM ${S} ORDER BY id`,
        )
      ).rows;

    await run(`CREATE TABLE ${T} (id BIGINT NOT NULL, region VARCHAR, amount BIGINT)`);
    const firstInsert = await run(
      `INSERT INTO ${T} VALUES (3, 'west', 30), (1, 'east', 10)`,
    );
    const secondInsert = await run(
      `INSERT INTO ${T} VALUES (4, 'east', 40), (2, 'west', 20)`,
    );
    assert.ok(firstInsert.queryId && secondInsert.queryId, "pre-maintenance inserts return query IDs");
    assert.deepEqual(await readT(), initial);

    await run(`CREATE TABLE ${C} CLONE ${T}`);
    assert.deepEqual(await readClone(), initial, "pre-maintenance clone sees the initial rows");

    await run(`CREATE STREAM ${S} ON TABLE ${T}`);
    assert.deepEqual(await readStream(), [], "new stream starts without initial rows");
    assert.deepEqual((await run(`SELECT SYSTEM$STREAM_HAS_DATA('${S}')`)).rows, [[false]]);

    // 2. 不正なクラスタリング指定は 4xx で拒否され、表もスナップショットも変わらない。
    const snapsBeforeInvalid = await snapshots("MAINT_MAIN");
    await rejected("cluster unknown column", `ALTER TABLE ${T} CLUSTER BY (missing_col)`);
    await rejected("cluster duplicate column", `ALTER TABLE ${T} CLUSTER BY (id, id)`);
    await rejected("cluster expression", `ALTER TABLE ${T} CLUSTER BY (id + 1)`);
    await rejected("cluster empty list", `ALTER TABLE ${T} CLUSTER BY ()`);
    await rejected("cluster direction", `ALTER TABLE ${T} CLUSTER BY (id DESC)`);
    assert.deepEqual(
      await snapshots("MAINT_MAIN"),
      snapsBeforeInvalid,
      "rejected clustering specifications publish no snapshot",
    );

    // 3. 複数列の CLUSTER BY は既存データを同じコミットで並べ替え、1 スナップショットだけ増やす。
    const clusterOp = operationId();
    const cluster = await maintain("MAINT_MAIN", `ALTER TABLE ${T} CLUSTER BY (region, id)`, clusterOp);
    assert.ok(cluster.result.queryId, "CLUSTER BY returns a query ID");
    const snapsAfterCluster = cluster.after;
    assert.deepEqual(await readT(), initial, "CLUSTER BY preserves rows");
    assert.deepEqual(await readClone(), initial, "pre-maintenance clone survives CLUSTER BY");
    assert.deepEqual(await readStream(), [], "CLUSTER BY creates no stream changes");
    assert.deepEqual(
      (
        await run(
          `SELECT id, region, amount FROM ${T} AT(STATEMENT => '${secondInsert.queryId}') ORDER BY id`,
        )
      ).rows,
      initial,
      "pre-maintenance AT(STATEMENT) remains readable after CLUSTER BY",
    );
    await replay("MAINT_MAIN", `ALTER TABLE ${T} CLUSTER BY (region, id)`, clusterOp, snapsAfterCluster);
    assert.deepEqual(await readT(), initial);

    // 4. クラスタリング後の正当な書き込み。複数ファイルを作ってから COMPACT する。
    const fifth = await run(`INSERT INTO ${T} VALUES (5, 'east', 50)`);
    const sixth = await run(`INSERT INTO ${T} VALUES (6, 'west', 60)`);
    assert.ok(fifth.queryId && sixth.queryId);
    const beforeCompact = [
      ...initial,
      [5, "east", 50],
      [6, "west", 60],
    ];
    const streamDelta = [
      [5, "east", 50, "INSERT", false],
      [6, "west", 60, "INSERT", false],
    ];
    assert.deepEqual(await readT(), beforeCompact);
    assert.deepEqual(await readStream(), streamDelta);
    assert.deepEqual((await run(`SELECT SYSTEM$STREAM_HAS_DATA('${S}')`)).rows, [[true]]);

    const compactOp = operationId();
    const compact = await maintain("MAINT_MAIN", `ALTER TABLE ${T} COMPACT`, compactOp);
    assert.ok(compact.result.queryId, "COMPACT returns a query ID");
    const snapsAfterCompact = compact.after;
    assert.deepEqual(await readT(), beforeCompact, "multi-file COMPACT preserves every row");
    assert.deepEqual(await readClone(), initial, "pre-maintenance clone survives COMPACT");
    assert.deepEqual(await readStream(), streamDelta, "COMPACT creates no spurious stream changes");
    for (const [label, queryId] of [
      ["initial insert", secondInsert.queryId],
      ["pre-compaction insert", sixth.queryId],
    ]) {
      const expected = label === "initial insert" ? initial : beforeCompact;
      assert.deepEqual(
        (
          await run(
            `SELECT id, region, amount FROM ${T} AT(STATEMENT => '${queryId}') ORDER BY id`,
          )
        ).rows,
        expected,
        `AT(STATEMENT) for ${label} still returns the pre-maintenance snapshot`,
      );
    }

    await replay("MAINT_MAIN", `ALTER TABLE ${T} COMPACT`, compactOp, snapsAfterCompact);
    assert.deepEqual(await readT(), beforeCompact);
    assert.deepEqual(await readClone(), initial);
    assert.deepEqual(await readStream(), streamDelta);

    // 5. COMPACT 後の正当な書き込みと Stream 差分。
    const seventh = await run(`INSERT INTO ${T} VALUES (7, 'east', 70)`);
    assert.ok(seventh.queryId);
    assert.deepEqual(await readT(), [...beforeCompact, [7, "east", 70]]);
    assert.deepEqual(await readStream(), [...streamDelta, [7, "east", 70, "INSERT", false]]);
    assert.deepEqual(await readClone(), initial);

    // 6. キー列の削除拒否、操作IDの衝突、キー解除後の削除と書き込み。
    const K = `${schema}.MAINT_KEY`;
    await run(`CREATE TABLE ${K} (id BIGINT NOT NULL, grp VARCHAR, label VARCHAR)`);
    await run(`INSERT INTO ${K} VALUES (2, 'b', 'two'), (1, 'a', 'one')`);
    const keyOp = operationId();
    const keyCluster = await maintain("MAINT_KEY", `ALTER TABLE ${K} CLUSTER BY (grp, id)`, keyOp);
    await replay("MAINT_KEY", `ALTER TABLE ${K} CLUSTER BY (grp, id)`, keyOp, keyCluster.after);
    await rejected(
      "operation ID reuse with different SQL",
      `ALTER TABLE ${K} CLUSTER BY (id)`,
      keyOp,
      "OPERATION_ID_CONFLICT",
    );
    assert.deepEqual(
      await snapshots("MAINT_KEY"),
      keyCluster.after,
      "conflicting operation ID publishes no snapshot",
    );
    await rejected(
      "drop clustered key column grp",
      `ALTER TABLE ${K} DROP COLUMN grp`,
      undefined,
      "FEATURE_NOT_SUPPORTED",
      501,
    );
    await rejected(
      "drop clustered key column id",
      `ALTER TABLE ${K} DROP COLUMN id`,
      undefined,
      "FEATURE_NOT_SUPPORTED",
      501,
    );
    assert.deepEqual(
      (await run(`SELECT id, grp, label FROM ${K} ORDER BY id`)).rows,
      [
        [1, "a", "one"],
        [2, "b", "two"],
      ],
    );
    const dropKey = await maintain("MAINT_KEY", `ALTER TABLE ${K} DROP CLUSTERING KEY`, operationId());
    assert.ok(dropKey.result.queryId, "DROP CLUSTERING KEY returns a query ID");
    await run(`ALTER TABLE ${K} DROP COLUMN id`);
    assert.deepEqual(
      (await run(`SELECT grp, label FROM ${K} ORDER BY grp`)).rows,
      [
        ["a", "one"],
        ["b", "two"],
      ],
    );
    await run(`INSERT INTO ${K} VALUES ('c', 'three')`);
    assert.deepEqual(
      (await run(`SELECT grp, label FROM ${K} ORDER BY grp`)).rows,
      [
        ["a", "one"],
        ["b", "two"],
        ["c", "three"],
      ],
    );

    // 7. 空の表でも各保守は 1 スナップショットを公開し、解除後の書き込みも動く。
    const E = `${schema}.MAINT_EMPTY`;
    await run(`CREATE TABLE ${E} (id BIGINT, label VARCHAR)`);
    await maintain("MAINT_EMPTY", `ALTER TABLE ${E} CLUSTER BY (id)`, operationId());
    await maintain("MAINT_EMPTY", `ALTER TABLE ${E} COMPACT`, operationId());
    assert.deepEqual((await run(`SELECT id, label FROM ${E} ORDER BY id`)).rows, []);
    await maintain("MAINT_EMPTY", `ALTER TABLE ${E} DROP CLUSTERING KEY`, operationId());
    assert.deepEqual((await run(`SELECT id, label FROM ${E} ORDER BY id`)).rows, []);
    await run(`INSERT INTO ${E} VALUES (1, 'first')`);
    assert.deepEqual((await run(`SELECT id, label FROM ${E} ORDER BY id`)).rows, [[1, "first"]]);
    await maintain("MAINT_EMPTY", `ALTER TABLE ${E} CLUSTER BY (id)`, operationId());
    await maintain("MAINT_EMPTY", `ALTER TABLE ${E} COMPACT`, operationId());
    assert.deepEqual((await run(`SELECT id, label FROM ${E} ORDER BY id`)).rows, [[1, "first"]]);

    // 8. 行アクセス・マスキングで隠れた行と格納値を保守が変えない。
    const P = `${schema}.MAINT_POLICY`;
    const maskName = `${schema}.MAINT_MASK`;
    const rowName = `${schema}.MAINT_ROW`;
    await run(`CREATE TABLE ${P} (id BIGINT, region VARCHAR, secret VARCHAR)`);
    await run(
      `INSERT INTO ${P} VALUES (1, 'east', 'e1'), (2, 'west', 'w2'), (3, 'east', 'e3'), (4, 'west', 'w4')`,
    );
    await run(`CREATE MASKING POLICY ${maskName} AS (v VARCHAR) RETURNS VARCHAR -> 'MASKED'`);
    await run(
      `CREATE ROW ACCESS POLICY ${rowName} AS (r VARCHAR) RETURNS BOOLEAN -> r = 'west'`,
    );
    await run(`ALTER TABLE ${P} MODIFY COLUMN secret SET MASKING POLICY ${maskName}`);
    await run(`ALTER TABLE ${P} ADD ROW ACCESS POLICY ${rowName} ON (region)`);
    const visibleBefore = await run(`SELECT id, region, secret FROM ${P} ORDER BY id`);
    assert.deepEqual(visibleBefore.rows, [
      [2, "west", "MASKED"],
      [4, "west", "MASKED"],
    ]);
    await maintain("MAINT_POLICY", `ALTER TABLE ${P} CLUSTER BY (id)`, operationId());
    await maintain("MAINT_POLICY", `ALTER TABLE ${P} COMPACT`, operationId());
    assert.deepEqual(
      (await run(`SELECT id, region, secret FROM ${P} ORDER BY id`)).rows,
      visibleBefore.rows,
      "maintenance keeps row filtering and masking in effect",
    );
    await run(`ALTER TABLE ${P} DROP ROW ACCESS POLICY ${rowName}`);
    await run(`ALTER TABLE ${P} MODIFY COLUMN secret UNSET MASKING POLICY`);
    assert.deepEqual(
      (await run(`SELECT id, region, secret FROM ${P} ORDER BY id`)).rows,
      [
        [1, "east", "e1"],
        [2, "west", "w2"],
        [3, "east", "e3"],
        [4, "west", "w4"],
      ],
      "maintenance preserves hidden rows and stored masked values",
    );
  }

  // Result cache must not hide broken Time Travel or clone reads in this shared session.
  await run("ALTER SESSION SET USE_CACHED_RESULT = FALSE");
  try {
    await checks();
  } finally {
    await run("ALTER SESSION SET USE_CACHED_RESULT = TRUE").catch(() => {});
  }
}
