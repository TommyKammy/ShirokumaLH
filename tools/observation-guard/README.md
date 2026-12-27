# observation-guard（段階3E-01B-0 / B0-03・04・06）

ローカルだけで動く独立監視 CLI・使用量台帳・RC1 設定監査・模擬停止の手順。Node.js 標準ライブラリだけを使い、依存パッケージ、ネットワーク、資格情報、環境ファイル、Docker、Cloudflare API、`target/` には触れない。模擬資源はすべて `--state` で指定したローカルディレクトリ内のファイルで、本番操作は行わない。

参照: [3E-01A 調査記録](../../docs/measurements/stage-3e-01a.md)、[3E-01B 計画](../../docs/plans/stage-3e-01b.md)。本ツールは B-0 のローカル準備であり、B-1 / B-2 の本番観測・課金の許可ではない。

## ファイル

| ファイル | 内容 |
|---|---|
| `cli.mjs` | 独立監視・台帳・監査・模擬停止・持越の CLI 入口 |
| `lib/ledger.mjs` | 観測ID別の追記型台帳、費用・割当・しきい値・鮮度・フェイルクローズ判定 |
| `lib/audit.mjs` | RC1 設定の読み取り専用監査（`.json` / `.jsonc`） |
| `lib/stop.mjs` | 別プロセス監視、独立模擬緊急停止、停止報告の再照合 |
| `lib/fsutil.mjs` | ローカルファイルの検証、厳密な日時解析、排他ロック、fsync 付き書き込み |
| `demo.mjs` | 外部操作なしで再現できるデモ |
| `test/*.test.mjs` | 失敗系を含むローカル回帰試験 |

状態は `--state DIR` の下の `observations/<観測ID>/` に分離される。観測IDは `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`。ディレクトリは 0700、状態ファイルは 0600 で作る。同じ `--state` に複数の観測IDを置いても台帳は混ざらない。

`init` は `config.json`・`ledger.jsonl`・`violations.jsonl`・初期状態（`at: null`）の `heartbeat.json` を作る。台帳・違反記録のファイルが消えていた場合、空の台帳として扱わず `journal_missing` でフェイルクローズする。

## 1. 観測設定と割当（B0-03）

`init` に渡す設定 JSON の例:

```json
{
  "schema": "observation-guard/config/v1",
  "observationId": "obs-3e01b-001",
  "window": {
    "start": "2026-12-31T23:50:00.000Z",
    "deadline": "2027-01-01T03:50:00.000Z"
  },
  "maxTotalSeconds": 3600,
  "maxConcurrent": 1,
  "heartbeatTimeoutMs": 300000,
  "isolationLabel": "synthetic-isolated",
  "dailyRunSeconds": 900,
  "maxRunSeconds": 900,
  "stopMarginSeconds": 300,
  "loadMode": "normal",
  "measurementFreshnessMs": 300000,
  "requiredMetrics": ["counter:doRequests"],
  "projection": { "minElapsedMs": 300000 },
  "quotas": [
    {
      "name": "observation-seconds",
      "metric": "seconds",
      "remaining": 11000,
      "otherUse": 1000,
      "teardownReserve": 0,
      "requested": 1000
    },
    {
      "name": "do-requests",
      "metric": "counter:doRequests",
      "remaining": 41000,
      "otherUse": 0,
      "teardownReserve": 0,
      "requested": 4000
    }
  ]
}
```

- 必須キーは `schema`・`observationId`・`window`・`maxTotalSeconds`・`maxConcurrent`・`heartbeatTimeoutMs`・`isolationLabel`・`quotas`。その他は上記の既定値を持つ。余分なキーは拒否する。
- `window.start` / `deadline` はタイムゾーン付き ISO-8601（または epoch ミリ秒）。`2026-02-30`・`24:00`・不正な時差など実在しない暦日・時刻は拒否する（`invalid_window_start` など）。
- **上限と固定値**
  - `maxTotalSeconds`: `0 < x <= 3600`。3601 以上は `max_total_seconds_exceeds_3600`。
  - `dailyRunSeconds`: `1..900`（既定 900）。UTC 日の累積が 900 を超えると `daily_seconds_limit:<UTC日>`。
  - `maxRunSeconds`: `1..900`（既定 900）。起動中の経過が 900 秒を超えると `run_seconds_limit`。
  - `stopMarginSeconds`: ちょうど `300`。1回の上限に足す独立停止の余裕で、最大寿命は `maxRunSeconds + 300`。超過は `run_lifetime_exceeded`。
  - `maxConcurrent`: `1` 固定。
  - `loadMode`: `normal`（計測鮮度の上限 5 分 = `300000` ms）または `highLoad`（上限 1 分 = `60000` ms）。`measurementFreshnessMs` は省略時に `normal` は 300000、`highLoad` は 60000。上限を超える設定は拒否する。
  - `projection.minElapsedMs`: `0` から鮮度上限（`normal` は 300000、`highLoad` は 60000）まで。省略時は鮮度上限。これより大きくして予測超過判定を無効化することはできない。
  - `isolationLabel`: 短い識別子。起動・使用量イベントの `isolation` と一致しないと隔離逸脱で停止。
- **残量からの割当**: 各 quota は `available = remaining - otherUse - teardownReserve` を計算し、`requested <= available / 10` を必須とする。10% を超える要求、控除後に残量がない場合、未知の metric は `init` を拒否する。DO 要求カウンタ（`counter:doRequests` など DO request 系 metric）はさらに `requested <= 40000`。超過は `do_quota_exceeds_40000`。
- metric: `seconds`、`vcpuSeconds`、`memoryGiBSeconds`、`diskGBSeconds`、`costUsd`、`counter:<名前>`。`requiredMetrics` に quota 外も含めて必須計測を追加できる。quota の metric も必須計測として扱う。
- 費用と資源係数は `apps/warehouse/src/budget.ts` と同じ（lite は 3600 秒で USD 0.007254、standard-1 は USD 0.074016、standard-4 は USD 0.40104）。

### 増分イベント

`record --event FILE|-` に渡す JSON:

```json
{
  "eventId": "evt-original-001",
  "observationId": "obs-3e01b-001",
  "kind": "original",
  "at": "2026-12-31T23:59:00.000Z",
  "billingPeriod": "2026-12",
  "instanceType": "lite",
  "durationSeconds": 300,
  "isolation": "synthetic-isolated",
  "launchId": "launch-001",
  "counters": { "doRequests": 120 },
  "additionalCostsUsd": { "workers": 0.12, "durableObjects": 0.03 }
}
```

- 必須: `eventId`、`observationId`、`kind`、`at`、`instanceType`、`durationSeconds`、`isolation`。
- `kind` は `original`（元）・`restore`（復元）・`management`（管理）。用途別に分けて集計し、総量は全用途を合算する。
- `instanceType` は `lite` / `basic` / `standard-1` / `standard-4`。`durationSeconds` は 0 以上の増分（0 秒イベントは `counters` または `additionalCostsUsd` が必要）。
- `billingPeriod` は任意の請求期間ラベル（省略時は `unspecified`）。UTC 月・UTC 日・請求期間は `at` から内訳を作る。内訳は期間や月日の跨ぎ、再起動でリセットせず、累積総量は維持する。
- `counters` は 0 以上の増分。**キーを明示した 0 は「計測済み 0」**、キーが無い場合は「欠測」として扱う。設定した quota metric や `requiredMetrics` が自身のイベントで欠測なら `quota_metric_missing:<quota名>` / `required_metric_missing:<metric>` で停止し、0 として通さない。
- `additionalCostsUsd` は **Container 以外の追加費用**（USD）をカテゴリ別に合算する入力。0 秒イベントでも入力でき、Container 費用と合算して 0.5 / 1 / 1.5 / 2 の費用判定に反映する。負数・未知カテゴリ・非数値は拒否する。
- `isolation` が設定と異なる使用量も会計には保存するが、隔離逸脱として停止ラッチを残す。
- `launchId` を付ける場合は事前に `launch` で登録した起動IDに限る。起動の未報告経過を差し引くために使う。
- 同じ `eventId` の完全に同じ再送は重複として無視し二重計上しない。同じ `eventId` で内容が異なる場合は `event_conflict` として拒否し停止ラッチを残す。
- 追記は fsync 付きで `ledger.jsonl` に保存する。壊れた行や不完全な最終行は `journal_corrupt`、ファイル消失は `journal_missing` として拒否する。

### 計測の鮮度

- 自身の使用量イベント（持越イベントを除く）の最新 `at` を全体の計測時刻として、評価時刻との差を `measurementFreshnessMs` と比較する。自身のイベントが無ければ `measurement_missing`、差が上限を超える（または未来時刻で負になる）と `measurement_stale`。
- **必須指標ごとの鮮度**も検査する。各 quota metric と `requiredMetrics` について、自身のイベントでその指標を最後に観測した時刻（カウンタはキーを明示したイベント、その他は自身の使用量イベント）が期限を超えると `quota_metric_stale:<quota名>` / `required_metric_stale:<metric>` で停止する。
- 欠測は `quota_metric_missing:<quota名>` / `required_metric_missing:<metric>`。管理イベントだけの計測や B-1 からの持越は、B-2 の DO カウンタなどの当回計測を満たさない。
- 通常は 5 分以内、高負荷時は `loadMode: "highLoad"` で 1 分以内。ハートビートが生きていても計測が古ければ停止する。設定で上限を緩めることはできない。

### 起動の登録

`launch --launch FILE|-` の通常の起動申請では `at` と `--now` を省略する。台帳のロック取得と読み込み後に一度だけ取得した評価時刻を起動時刻として保存する。以下は起動前に渡す申請例。

```json
{
  "observationId": "obs-3e01b-001",
  "launchId": "launch-001",
  "kind": "original",
  "isolation": "synthetic-isolated",
  "plannedSeconds": 600
}
```

`finish --finish FILE|-` は `{ "observationId": "...", "launchId": "launch-001", "at": "..." }`。

- **期間開始前の起動は禁止**。評価時刻または起動時刻が `window.start` より前なら `before_window_start` を記録して拒否・停止する。開始前の `status` は `hold`（`before_window_start`）で許可しない。
- **未来・遡及起動の拒否**: 時刻指定の予行で明示した起動時刻 `at` は評価時刻と一致しなければならない。保存済み記録の `at` は必須。未来なら `future_launch`、過去なら `retroactive_launch` を記録して拒否・停止する。
- `plannedSeconds`（見込秒）は `0 < x <= maxRunSeconds`。省略時は保守的に `maxRunSeconds`（既定 900）を使う。
- **起動前の見込照合**: 起動を記録する前に、(1) `plannedSeconds + stopMarginSeconds(300)` が `deadline` までの残り時間に収まるか（`planned_exceeds_window`）、(2) 現在の有効秒数 + 見込秒 + 停止余裕 300 が `maxTotalSeconds` に収まるか（`planned_exceeds_total`）、(3) 見込秒を UTC 日別に按分した値が当日の累積と合わせて `dailyRunSeconds` に収まるか（`planned_exceeds_daily`）を照合し、収まらなければ起動を拒否する。
- 同時に有効な起動は 1 まで。同じ `launchId` の再登録、同時 2 件目、隔離ラベル不一致、期限後の起動はフェイルクローズ（`duplicate_launch_id` / `concurrency_exceeded` / `isolation_escape` / `deadline_exceeded`）。
- 起動が `hold` または `stop` のときは拒否する。`finish` は停止後も記録できる。
- **未報告経過の考慮**: 未終了・終了済みの両方の起動で「経過秒数 − その起動IDに紐づく報告済み秒数」を未報告分として保持し、累積秒数・秒数 quota・最大秒数・費用判定（標準-4 の最悪単価）に加算する。`finish` しても未報告分は消えず、実績報告で初めて置き換わる。日次上限は報告済み秒数を差し引いた未報告分だけを該当 UTC 日に加算する（報告済みと経過の二重計上をしない）。起動の実時間が `maxRunSeconds` を超えると `run_seconds_limit`、`maxRunSeconds + 300` を超えると `run_lifetime_exceeded`。
- 起動追加後の再判定が `stop` になった場合、`allowed: true` は返さず `post_launch_stop` として拒否する（起動記録自体は残る）。

### しきい値とフェイルクローズ

| 対象 | 50% / USD 0.5 | 70% / USD 1 | 80% / USD 1.5 | 90% / USD 2 |
|---|---|---|---|---|
| 累積秒数（`maxTotalSeconds` 比）と各 quota（割当比） | `notice` | `warn`（再予測） | `hold`（新規起動を拒否） | `stop`（ラッチ） |
| 費用（USD、Container 費用＋追加費用＋未報告起動の最悪見積もり） | `notice` | `warn`（`cost_reestimate`） | `hold`（`cost_hold`） | `stop`（`cost_stop`） |

- 累積秒数が `maxTotalSeconds` 以上で `seconds_limit`、費用が USD 2 以上で `cost_stop`。UTC 日次の累積が `dailyRunSeconds` を超えると `daily_seconds_limit:<UTC日>`。
- 予測超過: `projection.minElapsedMs`（上限は照合間隔と同じ 5 分 / 1 分）を下限に、**持越分は固定値のまま**、当回の報告済み増分＋未報告見積もりだけに時間係数を掛けて線形予測する（`持越 + 当回増分 × 係数`）。B-1 の持越秒数が B-2 冒頭で窓全体に拡大されて過大計上されることはない。予測秒数が上限超過で `projected_seconds_overage`、予測費用が USD 2 以上で `projected_cost_overage`、予測 quota 使用量が割当超過で `projected_quota_overage:<名前>`。いずれもフェイルクローズする。
- 欠測・指標別鮮度切れ: quota metric 欠測で `quota_metric_missing:<名前>`、`requiredMetrics` 欠測で `required_metric_missing:<metric>`、指標別に古いと `quota_metric_stale:<名前>` / `required_metric_stale:<metric>`、計測自体が無い・古いと `measurement_missing` / `measurement_stale`。
- 監視断: ハートビートが無い・壊れている・`heartbeatTimeoutMs` を超えたら `monitoring_interrupted`。ハートビートの間隔が `heartbeatTimeoutMs` を超えた後の書き込みは `heartbeat_interrupted` で拒否し、`monitoring_interrupted` をラッチする。ハートビートファイルの削除や時刻の後戻りも拒否する。途絶後に新しいハートビートで復活させることはできない。
- `hold` は起動を拒否するが停止ラッチではない。`stop` は `guard-state.json` に理由を保存するラッチで、再起動後も解除されない。自動再開コマンドは無い。監視断・違反を検出した `status` もラッチを保存する（フェイルクローズ）。
- 停止ラッチ後も、実際の使用量を会計するための `record` は増分として保存できる。`heartbeat` / `launch` / `carryover` / `sim-init` は拒否する。

### B-1 から B-2 への持越

別の観測IDに B-1 の使用量（Container 費用・追加費用・秒数・カウンタ・請求期間・用途）をコピーし、B-2 の累積としきい値判定に含められる。

```bash
node tools/observation-guard/cli.mjs carryover \
  --state "$STATE" --from "$B1_OBS" --to "$B2_OBS"
```

- B-1 の台帳が無い・壊れている場合は `journal_missing` / `journal_corrupt` で失敗する（空扱いしない）。
- **持越前の照合必須**: B-1 に未終了の起動がある、または終了済み起動に未報告秒数が残っている場合は `source_unreconciled`（終了コード 1）で拒否する。B-1 の起動を `finish` し、実績を報告して照合を完了してから実行する。
- 初回に元の観測 ID とイベント ID から `carry-<hash>` を作り、以降の持越でもその ID を使う。直接と経由の合流時も1件だけ計上し、元の観測へ戻る持越は一括で追記前に拒否する（`carryover_cycle`）。旧版で多段持越した合成台帳の ID は自動復元できない。旧台帳を保存し、新規台帳で各観測の原始イベントから再集計する。
- コピー先では `carryoverFrom` を保持し、`totals.bySource` と `totals.carryoverEvents` で内訳を確認できる。合計の費用・秒数・要求数は B-1 と B-2 の合算になる。
- 持越イベントは B-2 自身の計測鮮度・必須 metric の計測済み判定には使わない。B-2 でも自身の新しい計測イベント（必要なカウンタを明示）を記録する。持越分は予測でも固定値として扱う。

## 2. RC1 設定監査（B0-04）

読み取り専用で、次の固定値を維持しているか監査する。設定は変更しない。

| 項目 | 期待値 |
|---|---|
| 同時実行 | `1` |
| 日次実行秒 | `900` |
| 保存上限 | `1073741824` バイト（1 GiB） |
| 超過許容額 | USD `0` |

正規化スナップショットの JSON:

```json
{
  "schema": "observation-guard/rc1-settings/v1",
  "maxConcurrent": 1,
  "dailyRunSeconds": 900,
  "storageLimitBytes": 1073741824,
  "overageUsd": 0
}
```

```bash
# 正規化スナップショット（数値は JSON の数値型で厳密比較）
node tools/observation-guard/cli.mjs audit-config --settings snapshot.json

# wrangler 形式のローカル設定2ファイル（.jsonc のコメント・末尾カンマ可、読み取り専用）
node tools/observation-guard/cli.mjs audit-config \
  --warehouse apps/warehouse/wrangler.check.json \
  --edge apps/edge/wrangler.check.json
```

- warehouse 側は `MAX_CONCURRENT_CONTAINERS` と `OVERAGE_USD`、edge 側は `MAX_RUNNING_INSTANCES`・`DAILY_RUN_SECONDS`・`STORAGE_LIMIT_BYTES` を読む。両方の同時実行値が 1 で一致することを確認する。
- 不一致・欠落・型不正は `ok: false` と `findings`（`concurrency_not_1`、`concurrency_mismatch`、`daily_not_900`、`storage_not_1gib`、`overage_not_0`）を返す。終了コードは合格 0、不一致 1、入力・JSON 異常 2。
- 出力とレポートには上記4項目と findings だけを含め、`vars` の他の値（秘密になり得る値）は表示しない。

## 3. 別プロセス監視と模擬停止（B0-06）

すべてローカルファイルの模擬資源。Docker・Cloudflare・本番の停止操作は一切しない。

1. 観測を `init` し、主担当プロセスが定期 `heartbeat` を書く。
2. `sim-init --instances N` で模擬資源を準備する（既定 1 台・1 リース）。模擬資源は `simulation/` 配下の `ingestion.json`・`schedules.json`・`budget.json`・`instances.json`・`independent-stop.json`。
3. 主担当とは別のプロセスで `watch` を動かす。`watch` はハートビートと計測鮮度を監視し、途絶（監視断）または他の停止条件を検出すると、同じ `--state` の模擬資源に対して次を順に実行する。
   - 投入停止（`ingestion`）
   - 定期処理停止（`schedules`）
   - Budget 停止（`budget`: `halted=true`、リース失効）
   - 独立停止（`independent_stop`: Budget と別経路で全稼働インスタンスを停止）
   - 0台0リース照合（`reconcile`: running=0 かつ active leases=0）
4. すべて成功して照合まで 0/0 なら `stop-report.json` は `confirmed`。1つでも失敗、残存、照合失敗があれば `unconfirmed` とし、成功済みの停止は維持するが自動再開しない。停止ラッチは解除できない。
5. 失敗注入は `sim-init --fail <action>`（`ingestion` / `schedules` / `budget` / `independent_stop` / `reconcile`）。失敗した部品は未確認のまま残る。`heartbeat` と `sim-primary` は停止ラッチ後 `guard_stopped`（終了コード 1）で拒否される。
6. **独立の模擬緊急停止**: `watch` は通常ロックのタイムアウト（`--lock-timeout-ms`、既定 500 ms）、台帳・違反記録の消失/破損、設定の破損、その他の監視例外を検出すると、通常ロック・設定・台帳・停止ラッチに依存せず、専用の `.emergency-lock` で模擬停止を実行する。結果は常に `unconfirmed` として `emergency-stop.json`（永続停止印）と `stop-report.json` に記録する。緊急停止後は `heartbeat`・`launch`・`sim-init`・`carryover` を拒否し、`stop-report.json` を消しても `emergency-stop.json` が残る限り復活できない。手動確認用に `emergency-stop` コマンドもある。
7. **既存停止報告の再照合**: `status` と `simulateStop` は既存の `stop-report.json` が `confirmed` でも、現在の模擬資源とアクション結果を必ず再照合する。残存インスタンス（`residual_instances`）、有効リース（`residual_leases`）、未停止の投入・定期・Budget・独立停止、既存の失敗やアクション失敗があれば `unconfirmed` に降格して保存し、`stop_unconfirmed` をラッチする。再試行で残存を止めても、いったん検出した異常がある限り `confirmed` には戻さない。

### 手動・短い確認

```bash
STATE=/path/to/local/state
OBS=obs-3e01b-001

node tools/observation-guard/cli.mjs init --state "$STATE" --config config.json
node tools/observation-guard/cli.mjs sim-init --state "$STATE" --observation "$OBS" --instances 1
node tools/observation-guard/cli.mjs heartbeat --state "$STATE" --observation "$OBS"
# 主担当プロセス相当（別プロセス）:
node tools/observation-guard/cli.mjs sim-primary --state "$STATE" --observation "$OBS" --beats 3 --interval-ms 100
# 独立監視プロセス（別プロセス）:
node tools/observation-guard/cli.mjs watch --state "$STATE" --observation "$OBS" --poll-ms 25
# ハートビート途絶後、watch が 0 で終了し stop-report.json が confirmed になる。
# 障害時の独立緊急停止（通常ロック不使用、終了コード 1、unconfirmed）:
node tools/observation-guard/cli.mjs emergency-stop --state "$STATE" --observation "$OBS" --reason manual_emergency_stop
```

`--now` / `--at` はタイムゾーン付き ISO-8601 または epoch ミリ秒。実在しない暦日・時刻は拒否する。指定を省略すると実時刻を使う。`watch --once` は1回だけ評価する（停止条件があれば模擬停止まで実行）。

## 4. 終了コード

| コード | 意味 |
|---:|---|
| 0 | 成功、許可（`ok` / `notice` / `warn`）、監査合格、模擬停止 `confirmed` |
| 1 | 保留・停止による拒否、停止ラッチ、監査不一致、模擬停止 `unconfirmed`、`guard_stopped`、緊急停止 |
| 2 | 引数・設定・JSON・状態ファイル・ロック・破損のエラー（フェイルクローズ） |

`record` は増分を保存できた場合 0（評価結果が hold/stop でも保存自体は成功）、`finish` は保存できた場合 0、`carryover` は成功時 0、`status` は許可されていれば 0、hold/stop なら 1。`emergency-stop` は常に 1。エラーは stderr に `{ "ok": false, "code": "...", "message": "..." }` を出す。

## 5. 再現デモとテスト

```bash
# 再現可能なローカルデモ（一時ディレクトリだけを使い、終了時に削除。--keep で保持）
node tools/observation-guard/demo.mjs

# 回帰試験（Node 標準の node:test のみ）
node --test tools/observation-guard/test/*.test.mjs
```

デモの確認内容:

1. RC1 設定監査: 期待値は合格、`overageUsd: 2` は不一致、raw `.jsonc` 監査で無関係な値を出力しない。
2. 使用量台帳: 元・復元・管理の増分、重複排除、UTC 月と請求期間の跨ぎ、10% 以内の割当。
3. 別プロセス: 主担当相当の子プロセスがハートビートを止め、独立した `watch` 子プロセスが途絶を検知して模擬停止し、投入・定期・Budget・独立停止・0台0リース照合が確認済みになる。停止後の `heartbeat` と `launch` は拒否される。
4. 失敗注入: 独立停止失敗で `unconfirmed`・稼働1台残存・`autoResume: false` となり、停止ラッチは解除されない。

試験では上記に加え、台帳消失・破損、通常ロック詰まり、監視例外での独立緊急停止と永続停止印、既存停止報告の再照合、DO 必須カウンタ欠測と指標別鮮度（管理イベント・B1 持越で隠れないこと）、計測鮮度 5 分 / 1 分、ハートビート途絶後の復活拒否、実在しない暦日拒否、期間開始前・未来・遡及起動の拒否、見込秒＋停止余裕 300 の窓・総量・日次照合、日次・1回・停止余裕・最大秒数上限、DO 割当上限、未報告起動経過の終了後保持と日次の二重計上防止、0 秒追加費用、B1→B2 持越の照合必須と予測の固定扱いを確認する。

## 6. 残課題・限界

- 模擬資源と監視はローカルファイルだけの予行であり、実際の Workers / Durable Objects / Containers / Budget 停止や Cloudflare の課金確認ではない。3E-01B 本番の開始・課金は別途の明示合意と [観測手順](../../docs/ops/stage3b-observation.md) に従う。
- 費用は CPU 使用率 100% 仮定の保守的な見積もりで、確定請求額ではない。無料枠・税・通信・R2 等は含めない。
- 予測は経過時間に基づく線形予測で、`projection.minElapsedMs` により初期の過敏な停止を抑える。実際の負荷特性に合わせて設定する。
- 同一 OS 利用者が状態ファイルやラッチを直接書き換えることまでは防がない。監査・改ざん耐性が必要な本番では別の権限分離した証跡保存を使う。
- 同じ観測IDの再 `init` は拒否する。停止ラッチや `unconfirmed` を解除・再開するコマンドは持たないため、確認・是正後は新しい観測IDと新しい状態ディレクトリを使う。状態ロックが残っている場合は fail closed でタイムアウトし、勝手に削除・再開しない。
- 実際の設定ファイルを監査するコマンドは読み取り専用だが、実運用の本番設定を対象にする場合は運用者がパスを明示し、秘密値がレポートに出ないことを確認する。
