# 3B-06 本番観測とローカル予行の収集・照合手順

段階3の **3B-06（本番継続運転）** のための手順書。**[3E-01B](../plans/stage-3e-01b.md) は日程未定、Cloudflare 本番検証・課金は保留。** [3F](../plans/stage-3f.md) 全11工程合格（[10の予算再設計](../plans/stage-3f/10.md)を含む）、候補再固定と各回の別途合意が前提。既存 Workers Paid アカウントの隔離先で合成データだけを使う。B-1 は最大2時間、B-2 は24時間固定。下記の24〜72時間は汎用ツールの機械判定範囲で、PASS でも延長不可。この文書と `scripts/stage3b-observe.mjs` は**本番を操作しない**。運用者が取得したローカルのキャプチャファイルを読み、機械判定のレポートを書く。ネットワーク、資格情報、環境ファイルには触れない。

> [3E-01Bの第3版](../plans/stage-3e-01b.md#第3版の追加条件)と[第4版の追加条件](../plans/stage-3e-01b.md#第4版の追加条件)に[第5版の追加条件](../plans/stage-3e-01b.md#第5版の追加条件)と[第6版の追加条件](../plans/stage-3e-01b.md#第6版の追加条件)を併用。期間別予約と起動総時間の未確認時は開始不可。個別起動の通過に依存しない。10aで候補なしなら以後の観測は保留。統合版で経路が変われば10a〜cを再判定する。現行経路と[正式プローブの下限](../adr/0008-observation-budget.md#実行用の上限と試験器の一致)はいずれも不成立。起動前だけでなく、稼働中の停止開始期限と日跨ぎ実績の配賦も10c・06cで再検証する。再生と監査の提出上限だけで判定しない。10cの判定器改修・06cの再試験、実DO冷間測定計画、承認基準の照合、各回の合意までは実行保留。

判定基準とローカル検証結果は [docs/measurements/3b-06.md](../measurements/3b-06.md) にあり、実測の記録は本番観測後に追記する。現時点の証跡はすべて合成データによる予行であり、本番観測の代わりにはならない。

## 1. 実測と合成を区別する

キャプチャのルートに `meta.json` を置き、`provenance` を必ず明示する。

| `provenance` | 意味 | ツールの扱い |
|---|---|---|
| `measured` | 運用者が隔離された本番環境で取得した実測（合成データを投入してよい） | `verdict: PASS` / `production_eligible: true` になり得る。ただし本番限定の環境・24〜72時間・待機プール0などの条件を満たすこと |
| `synthetic` | ローカル予行、模擬データ、失敗注入 | 成功しても `verdict: REHEARSAL_PASS` / `production_eligible: false`。**本番の証跡にしない** |

- `measured` では `environment` が `kind: "cloudflare-isolated"`、`platform: "cloudflare"`、`account_class: "workers-paid-isolated"`、`isolated: true`、`warm_pool: 0` であり、観測窓が24時間以上72時間以下、`captured_at` が窓の終了以降であることを機械確認する。
- 合成の予行を `measured` に書き換えて通すことはできない。`collect --provenance` が `meta.json` と食い違えば失敗する。
- 認可 p95 の `measured` プローブは HTTPS で、`localhost` / `127.0.0.1` を拒否する。ローカルの予行値は必ず `synthetic` に置く。
- 請求は `cost.billing.basis` が `estimated` の間、レポートでも `provisional: true`・`billing_basis: "estimated"` と表示する。確定前の見込みを確定額として記録しない。

## 2. 既存の観測可能項目との対応

新しい観測用の製品コードや API は追加しない。既存の出力を使う。

| 対象 | 既存の取得元・観測項目 | キャプチャでの表現 |
|---|---|---|
| Cron → Workflows | `apps/edge/src/gc-workflow.ts` の `scheduled`（毎分 Task、GC は `17 18 * * *`）、`TaskWorkflow` / `CollectionWorkflow` の実行一覧、`wrangler tail --format json`（既存の `apps/edge/scripts/verify-auth.sh` と同じ形式） | `automation.cron` と `automation.workflows`（クラス、スロット、開始・終了、状態、試行回数、ステップ） |
| Task・Stream | `TABLE(INFORMATION_SCHEMA.TASK_HISTORY())` の `NAME, DATABASE_NAME, SCHEMA_NAME, RUN_ID, SCHEDULED_TIME, STATE, ERROR_CODE`（[metadata.rs](../../crates/sql/src/metadata.rs)）、`SYSTEM$STREAM_HAS_DATA`、出力表の行、`SHOW WAREHOUSES` | `automation.tasks.definitions` / `history` / `streams` / `outputs` / `expected_outputs` / `explanations`、`automation.retries`、`automation.stop_recovery` |
| Pipelines → R2 → Pipe | Pipelines の配信結果と R2 オブジェクト（key・etag・size）、`SHOW PIPES`、`INFORMATION_SCHEMA.LOAD_HISTORY` の `TABLE_NAME, FILE_NAME, STATUS, ROW_COUNT, ROW_PARSED, ERROR_COUNT, QUERY_ID`（[information.rs](../../crates/sql/src/information.rs)）、`ACCOUNT_USAGE.QUERY_HISTORY` / 操作台帳の Pipe 実行、対象表の行 | `ingestion.deliveries` / `r2_objects` / `pipe_runs` / `load_history` / `outputs` / `expected_outputs` / `empty_idle` / `scenarios` |
| 費用停止・撤去 | `SHOW LIMITS`（`running_instances, daily_run_time, storage, quarantined_storage, oldest_unsettled_operation, warm_pool`、[account.rs](../../crates/adapters/cloudflare/src/account.rs)）、`GET /v1/budget`（[budget.ts](../../apps/warehouse/src/budget.ts)）、Container の停止・再起動・エラーのダッシュボード/ログ、`GC completed` / `warehouse_stop_failed` / `instance_stop_report_failed`、Cloudflare の使用量・請求画面 | `cost.limits` / `budget` / `usage_reconciliation` / `billing` / `stops` / `teardown` |
| GC・CLONE・復元（参照） | 3B-01、3B-03、3B-04 の既存の観測（GC の `expired/unregistered/deleted/deferred`、共有行、別隔離先の復元、監査照会・ログ再生） | `management.gc` / `clone` / `restore` / `audit_replay` |
| 朝夜の認可 p95 | 3E-01B では[観測専用クライアント](../../apps/edge/scripts/observation-probe.md)を使用。`server.added_ms.p95`（応答ヘッダー `x-shirokuma-server-ms` を基にしたサーバー内計測）、`load`、`pairs`、`placement` の実際の colo | `p95.criteria` と `probes/*.json`（計測成功時の JSON をそのまま置く） |
| ログ補助 | `wrangler tail --format json` の `logs`・`exceptions`・`outcome`・`cpuTime` | `tail*.jsonl`。`collect` がテレメトリー要約（`GC completed`、遅延監査、停止失敗など）を作る。判定の主根拠は上記の照合済みデータで、ログは記録・確認用 |

## 3. 機械判定の条件（概要）

完全な定義は [3b-06.md](../measurements/3b-06.md) の仕様を参照。要点は次のとおり。

- **Cron → Workflows**：UTC の cron 式と観測窓（任意の `active_windows`）から期待スロットを計算し、同じクラスの Workflow 実行と突き合わせる。欠落・重複・予定外実行・失敗は説明（`explanations` に理由）がない限り 0 件でなければならない。`TaskWorkflow` は再試行上限5、`CollectionWorkflow` は3。内部ステップの再試行は別インスタンスに数えない。
- **Task・Stream**：`active_windows.start` を RESUME 時刻として `schedule_minutes` 間隔の予定を計算する。ただし実測の `TASK_HISTORY` は遅延通知で複数スロットをまとめることがあるため、説明なき欠落は 0 件とする。子 Task は親成功ごとに1回（`parent_run` があれば対応を検査、なければ件数で検査）。Stream の出力は期待キーごとにちょうど1回、`remaining_diff_rows = 0`、WHEN 偽の空振り中の warehouse 起動・エンジン照会は 0。再試行の記録は `effects = 1` かつ `double_apply = 0`。
- **Pipelines → R2 → Pipe**：delivery の全イベントが R2（key・etag・size）と Pipe 出力にちょうど1回現れる。まとめ到着（複数イベントの R2 オブジェクト）を観測し、部分失敗では成功済み部分の二重反映 0、失敗ファイルの再試行成功1回、LOAD_HISTORY の失敗→成功の整合を確認する。空待機の Pipe では `cycles > 0` かつ `engine_starts, inspects, prepares, sends, pipe_runs, ledger_delta, audit_events` がすべて 0。停止復帰は停止中実行0・再開後欠落0・重複0・二重反映0。
- **費用停止・撤去**：開始と終了の `SHOW LIMITS` が全行そろい、両端で稼働0・隔離0・未決着なし、全スナップショットで待機プール `limit=0, used=0`。Budget は有効リース・停止スイッチ・超過見積もり・使用量を確認する。停止シナリオは通常停止、予算到達/停止スイッチ、異常終了後の復帰、停止失敗/通知遅延の検知を必須とし、秒数上限、停止後の稼働0・有効リース0、検知・通知・独立停止を確認する。Account・Budget・実体の稼働秒数は許容差内で一致し、管理用（GC・CLONE 等）の秒数を含める。請求は `estimated` / `confirmed` を区別し、R2 の通信量・操作数と追加見込みが目標（既定3 USD 未満）に収まることを確認する。撤去は worker / workflows / d1 / r2_buckets / container_app / pipelines / tokens の確認、残存0、トークン失効、請求記録を含む。
- **GC・CLONE・復元**：GC 完了・deferred 0・共有行保持・削除がある場合の保存量減少、CLONE の共有行読み取り、別隔離先への復元と行・履歴一致・旧セッション拒否、監査照会とログ再生が指定上限内であることを確認する。
- **朝夜 p95**：日本時間9時台（morning）と23時台（night）のそれぞれについて、単独（`load=0`）と並行8本（`load=8`）の4条件が必要。各条件1,000対以上、サーバー内 `server.added_ms.p95` が単独20 ms以下・並行8本50 ms以下、並行負荷の `errors=0`、`requests>0`、実際の配置 colo（account / gate）が記録されていること。

## 4. 本番の実測取得手順（運用者向け・このタスクでは未実行）

本節の操作は本番観測の実施時に、利用者の了承と費用・停止条件の合意後に運用者が行う。`scripts/stage3b-observe.mjs` 自体は実行しない。

### 4.1 開始前

1. 対象を既存 Workers Paid アカウント内の隔離環境（専用の Worker・Workflow・D1・R2・DO・Container・Pipelines・監査先）に限る。AI は無効、待機プールは0、上限は同時1台・日次・保存上限を隔離用に設定する。既存の環境や共有制限を緩めない。
2. 開始・終了時刻（UTC、分単位で揃える）、B-2 の観測窓（24時間、延長なし）、追加費用の目標（B-1・B-2 合計 USD 3 未満）、停止しきい値、担当、撤去対象を記録する。秘密・アカウントID・非公開URLはキャプチャに書かない。
3. ローカルに非公開の作業ディレクトリ（例: `target/stage3b-observe/<label>/`。`target/` は追跡しない）を作る。
4. `meta.json` を作る。値は実測の事実だけを書く。

```json
{
  "schema": "stage3b-observe/v1",
  "provenance": "measured",
  "label": "3b06-2026-12-26-isolated",
  "captured_at": "2026-12-27T00:05:00.000Z",
  "window": { "start": "2026-12-26T00:00:00.000Z", "end": "2026-12-27T00:00:00.000Z" },
  "environment": {
    "kind": "cloudflare-isolated",
    "platform": "cloudflare",
    "account_class": "workers-paid-isolated",
    "isolated": true,
    "warm_pool": 0,
    "colo": "<実際の拠点>"
  }
}
```

### 4.2 SQL・API の生データを保存する

既存の SQL 入口で ACCOUNTADMIN のセッションから取得し、結果を JSON（`columns` と `rows`、または行オブジェクトの配列）で保存する。値の改変や合成値の混入はしない。

```sql
-- Task の予定と結果（生データ → task-history.json）
SELECT NAME, DATABASE_NAME, SCHEMA_NAME, RUN_ID, SCHEDULED_TIME, STATE, ERROR_CODE
FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())
ORDER BY SCHEDULED_TIME;

-- Pipe の取り込み履歴（生データ → load-history.json）
SELECT TABLE_NAME, FILE_NAME, STATUS, ROW_COUNT, ROW_PARSED, ERROR_COUNT, QUERY_ID
FROM INFORMATION_SCHEMA.LOAD_HISTORY
WHERE TABLE_NAME = 'EVENTS'
ORDER BY LAST_LOAD_TIME;

SHOW PIPES;      -- pipes.json
SHOW LIMITS;     -- 開始時 limits-start.json、終了/撤去前 limits-end.json
SHOW OPERATIONS; -- 操作の照合・未決着の確認
SHOW WAREHOUSES; -- 停止・稼働の確認

-- 監査・操作との突き合わせ（必要に応じて）
SELECT EVENT_ID, EVENT_TYPE, ROUTE, QUERY_ID, OPERATION_ID, EXECUTION_STATUS, ERROR_CODE, START_TIME, END_TIME
FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY
ORDER BY END_TIME DESC LIMIT 1000;
```

- `SHOW LIMITS` は `limits-start.json` と `limits-end.json` として保存する。`collect` はファイル名の `start` / `end` を phase として読む。SQL の列名は `name, limit, used, unit`。
- Budget DO の状態は既存の `GET /v1/budget`（Warehouse Worker の制御 API）から取得し、`budget-start.json` / `budget-after_stop.json` / `budget-end.json` に保存する。制御トークンはファイルに書かず、応答 JSON だけを保存する。`after_stop` は停止スイッチが有効なスナップショット（`halted: true`, `active: []`）にする。
- `wrangler tail shirokumalh-edge --format json ... > tail.jsonl`（既存の `verify-auth.sh` と同じ形式）で観測窓中のログを保存してよい。`collect` はログ中の `GC completed`、`GC deferred`、`pipe_audit_deferred`、`task_audit_deferred`、`warehouse_stop_failed`、`instance_stop_report_failed` と例外・outcome を要約する。サンプリングや欠落があり得るため、ログは判定の主根拠にしない。

### 4.3 Cron → Workflows → Task・Stream のキャプチャ

1. 隔離環境に、合成データの Stream・Task（親子、`WHEN SYSTEM$STREAM_HAS_DATA` を含む）と Warehouse を用意する。Task を RESUME した時刻と、停止復帰を試す場合は SUSPEND/RESUME の時刻を記録する。
2. Workflows の実行一覧（既存の Cloudflare の管理画面/API のエクスポート）から、`TaskWorkflow` と `CollectionWorkflow` の各インスタンスについて `id`、`class`、`slot`（または `created_at`）、`started_at`、`ended_at`、`state`、`attempts`、`steps` を `automation.json` の `workflows` に入れる。内部ステップの失敗・再試行は1インスタンス内の `attempts` として記録し、同じスロットの別インスタンスにしない。
3. `task-history.json` は上記 SQL の生データをそのまま置く。`TASK_HISTORY` には親実行 ID がないため、子 Task は親成功件数との対応（1対1）で機械判定される。親実行 ID を別途対応付けられる場合は `tasks.json` の履歴に `parent_run` を任意で足してよい。
4. `tasks.json` に Task 定義（`name, database, schema, schedule_minutes, parent, when_stream, active_windows`）、Stream（`name, task, source, expected_outputs`, `outputs`, `remaining_diff_rows`, `empty_cycles`, `skipped_runs`, `skipped_warehouse_starts`, `skipped_engine_queries`）を記録する。`active_windows` の `start` は RESUME 時刻（観測窓より前でもよい）、`end` は SUSPEND 時刻または観測終了。最初の予定は `start + schedule_minutes`。
5. 出力は対象表から合成キー（例: 入力 ID）ごとの件数を取得して `expected_outputs`（投入した一意キー）と `outputs`（観測した件数）を作る。製品が二重反映した場合は件数が2以上になるため、機械判定で検出できる。Stream の未消費差分は `SELECT SYSTEM$STREAM_HAS_DATA('...')` と出力表で確認し `remaining_diff_rows: 0` を記録する（残っていれば実測値の行数を書く）。
6. 空振り（WHEN 偽）の間に Warehouse が起動していないことを、Warehouse 状態・Budget/Container の稼働記録・`SHOW LIMITS` の使用量から確認し、`skipped_warehouse_starts: 0` を記録する。
7. 停止復帰は、Task/Stream を停止・再開（または Workflow/ワーカーを停止して再開）し、停止中の実行0、再開後の欠落0・重複0・二重反映0、復旧完了を `automation.stop_recovery` に記録する。予定された停止や遅延通知の集約で説明できる欠落だけを `automation.explanations` に理由付きで書く。説明のない欠落・重複は 0 件でなければならない。
8. 再試行は、Workflow の試行回数（`attempts > 1`）、Task の再照合、Pipe の再試行のいずれかで必ず1件以上観測する。`automation.retries` には `attempts >= 2, final_state: "SUCCEEDED", effects: 1, double_apply: 0` を記録する。

### 4.4 Pipelines → R2 → Pipe のキャプチャ

1. 監査用 Pipelines とは別に、合成イベントを R2 の取り込み用プレフィックスへ実配信する Pipelines を隔離環境に設定する。イベントには一意キーを付ける。
2. `deliveries.json`: 配信バッチごとに `id, event_ids, rows, r2_key, state, attempts, delivered_at`（最終的に `DELIVERED`）。
3. `r2-objects.json`: R2 の一覧から `key, etag, size, rows, event_ids`。まとめ到着では1オブジェクトに複数イベントが入る。
4. `pipe-runs.json`: `SHOW OPERATIONS` / `QUERY_HISTORY` / 操作台帳 / ログから、Pipe の実行 ID・予定・状態・`files`（key/etag/size）・行数・エラーを取得する。未決着（`RUNNING` 等）は残さない。
5. `load-history.json` は上記 SQL の生データ。`ingestion-outputs.json`（イベントキーごとの件数）と `expected-ingestion-outputs.json`（投入した一意イベント）を作る。
6. 次のシナリオを実施し、`ingestion-scenarios.json` に記録する。
   - **まとめ到着**：複数イベントを同じ R2 オブジェクトに到着させ、`coalesced_arrival: {observed: true, r2_key, event_ids, rows}`。全イベントが1回だけ反映されること。
   - **部分失敗**：複数ファイル/バッチの一方を失敗させ、成功済み部分はそのまま、失敗ファイルだけを再試行して1回成功させる。`partial_failure: {observed: true, failed_file, failed_status: "LOAD_FAILED", retry_status: "LOADED", successful_rows, failed_rows, retried_failed_file_success_count: 1, double_loaded_successful: 0}`。`failed_file` は `LOAD_HISTORY.FILE_NAME` と対応させる。
   - **再試行**：失敗→成功の再試行を `retry: {observed: true, attempts: 2, final_state: "SUCCEEDED", double_apply: 0}`。
   - **停止復帰**：Pipe を停止・再開（または配送を停止・再開）し、`stop_recovery: {observed: true, stopped_at, resumed_at, runs_during_stop: 0, missing_after_resume: 0, duplicates_after_resume: 0, double_apply: 0, recovered: true}`。
7. **空待機**：対象ファイルのない状態で、一時停止していない Pipe を観測窓の間動かす（起動前確認で一覧取得だけが行われ、エンジン起動・照会・台帳/監査の増加が0であること）。`empty-idle.json` に `{pipe, cycles, engine_starts: 0, inspects: 0, prepares: 0, sends: 0, pipe_runs: 0, ledger_delta: 0, audit_events: 0}` を記録する。`cycles` は実際に確認した周期数。

### 4.5 費用停止・撤去のキャプチャ

1. 開始前後の `SHOW LIMITS` を `limits-start.json` / `limits-end.json` に保存する。終了（撤去前）は稼働0・隔離0・未決着なしでなければならない。待機プールは既定0のままにする。
2. 既存の費用制御手順（[cloudflare-cost-guard.md](cloudflare-cost-guard.md)、[production-06b-containers.md](production-06b-containers.md)、[production-1a-11.md](production-1a-11.md)）に従い、次の停止を観測する。各記録には `kind, configured_seconds, observed_seconds, limit_seconds` を実測で入れ、`running_after: 0, active_leases_after: 0` を確認する。
   - 通常停止（アイドル）：`kind: "idle"`。`observed_seconds` は最後の利用から停止確認まで。上限は設定した自動停止＋報告遅延の許容値。
   - 予算到達・停止スイッチ：`kind: "budget"`（または `halt`）。`halted: true` の Budget スナップショットと、新しい起動が拒否された理由（例: `denied_reason: "halted"` / `"monthly_budget"`）および運用通知を記録する。
   - 異常終了後の復帰：`kind: "abnormal_exit"`。`detected: true`, `recovered: true`。
   - 停止失敗・通知遅延：`kind: "stop_failure"`（または `notification_delay`）。`detected: true`, `notified: true`、停止失敗では独立した停止手段を使った `independent_stop: true`。ログの `warehouse_stop_failed` / `instance_stop_report_failed` なども確認する。
3. `usage-reconciliation.json`: Account の `SHOW LIMITS` の稼働秒数、Budget DO のリース秒数、Container の請求/計測秒数を並べ、管理用（GC・CLONE 等）を `management_seconds` として計上し、`included_management: true` と `tolerance_seconds` を記録する。実測の秒数が許容差を超えて食い違う場合は原因を調べ、許容差を緩めて通さない。
4. `billing.json`: R2 の通信量（`r2_traffic_gb`, `r2_bytes`, `r2_class_a`, `r2_class_b`）、Workers/DO の要求数、Container の使用量、追加費用の見込み（`additional_usd`）と目標（`limit_usd`、既定3）を記録する。請求確定前は `basis: "estimated"`、確定後だけ `"confirmed"`。見込みを確定額として書かない。
5. `teardown.json`: 撤去完了後に、確認した資源カテゴリ（`worker, workflows, d1, r2_buckets, container_app, pipelines, tokens`）、`residual_resources: []`、稼働0・有効リース0・隔離0・未決着なし、`tokens_revoked: true`、`billing_recorded: true` を記録する。確認前に撤去したことにしない。

### 4.6 GC・CLONE・復元の参照記録

3B-01・3B-03・3B-04 の本番確認結果を `management.json` に要約する（個別の詳細は各項目の記録に残す）。GC は完了・`deferred: 0`・共有行保持・削除がある場合の保存量減少、CLONE は完了と共有行読み取り、復元は別隔離先・行と履歴の一致・旧セッション拒否、`audit_replay` は監査照会とログ再生のミリ秒および上限（例: `limit_ms: 2000`）を記録する。

### 4.7 朝9時台・夜23時台（日本時間）の p95

**3E-01B は[正式計画](../plans/stage-3e-01b.md)と[観測専用クライアント](../../apps/edge/scripts/observation-probe.md)を使う。以下の開発用コマンドは旧手順で、3E-01B では使用しない。**

```bash
# JST 9時台（UTC 0時台）と JST 23時台（UTC 14時台）に、それぞれ実行する
apps/edge/scripts/measure-authz.sh morning
apps/edge/scripts/measure-authz.sh night
```

- 結果は `target/edge-authz/<UTC時刻>-<label>-{alone,load}.json`。観測窓の実測である `morning` / `night` の4ファイル（単独・並行8本）を、加工せず `probes/` にコピーする。既存スクリプトは単独と並行8本を順に測り、各条件1,000対（暖機100対）が既定。
- 判定には `results[].path === 2` の `server.added_ms.p95`（サーバー内の追加時間）を使う。手元の往復時間 `added_ms` では判定しない。単独20 ms以下、並行8本50 ms以下。`pairs >= 1000`、`load === 8`、`load_stats.errors === 0`、`requests > 0`、`placement.account.colo` と `placement.gate.colo` があることを確認する。
- ローカルで測った値を本番の `measured` に混ぜない。本番で未達の場合は、実測・推奨構成・再判定の条件を [3b-06.md](../measurements/3b-06.md) に明示する。待機プールの効果は別測定とし、この観測では既定0を維持する。

### 4.8 収集と照合の実行

```bash
# キャプチャを1つのバンドルへ正規化（ローカルの読み込みのみ）
node scripts/stage3b-observe.mjs collect \
  --input target/stage3b-observe/<label> \
  --out target/stage3b-observe/<label>.bundle.json

# 機械判定（終了コード 0: 合格、1: 不合格、2: 入力・使い方の誤り）
node scripts/stage3b-observe.mjs verify \
  --bundle target/stage3b-observe/<label>.bundle.json \
  --out target/stage3b-observe/<label>.report.json
```

`collect` が直接正規化するファイル名は固定である。

- ルート: `meta.json`、`automation.json`、`tasks.json`、`task-history.json`、`streams.json`、`ingestion.json`、`deliveries.json`、`r2-objects.json`、`pipe-runs.json`、`load-history.json`、`ingestion-outputs.json`、`expected-ingestion-outputs.json`、`ingestion-scenarios.json`、`empty-idle.json`、`cost.json`、`limits-start.json` / `limits-end.json`（または `limits-<phase>.json`）、`budget-<phase>.json`、`usage-reconciliation.json`、`billing.json`、`stops.json`、`teardown.json`、`management.json`、`p95.json`、`tail*.jsonl`。
- `probes/*.json` またはルートの `probe*.json` / `*authz*.json` はプローブの JSON。3E-01B では[観測専用クライアント](../../apps/edge/scripts/observation-probe.md)の出力を使う。
- 判定レポートは `verdict`、`evidence`、`production_eligible`、`summary`、`checks[]`、`failures[]` を持つ。キャプチャの秘密・URL・アカウントIDはレポートに出力しない。バンドルにはプローブの接続先 `base` が含まれ得るため、`target/` に置いて追跡・共有しない。

### 4.9 記録と中止条件

- 実測後、`docs/measurements/3b-06.md`（または出口判定書）へ、観測窓・版・実際の colo・`Verdict`・失敗コード・p95 の実測・使用量・請求の確定/見込み・撤去結果を追記する。キャプチャや秘密はコミットしない。
- [費用制御手順](cloudflare-cost-guard.md)と段階3計画の中止条件に従い、予算超過見込み、使用量の追跡不能、意図しない起動や重複、隔離逸脱、説明不能の欠落・重複・二重反映を検知したら、投入と定期起動を止める。独立した停止手段（停止スイッチ・Container の停止・`--max-lifetime`）で稼働を止め、証跡を保全し、稼働0台と残存資源を確認してから中止として記録する。未達のまま再実行して成功扱いにしない。

## 5. ローカル予行と失敗系

本番を使わず、合成フィクスチャでツール自身と失敗検知を予行できる。

```bash
# 合成の基準ケース、実測形状のフィクスチャ（判定ロジック確認用）、72個の失敗注入
node scripts/stage3b-observe.mjs rehearse --out target/stage3b-observe/rehearsal.json

# 収集・照合・CLI・境界値・失敗コードの回帰試験
node --test scripts/stage3b-observe.test.mjs
```

- `rehearse` の出力はすべて `evidence: "synthetic"`。基準ケースは `REHEARSAL_PASS` / `production_eligible: false`、実測形状のフィクスチャは判定ロジックの確認であり実測ではない。72個の失敗注入はすべて `FAIL` になることを確認する。
- `rehearse` が合格することは本番 3B-06 の合格ではない。ローカルの製品コードを変更していないため、実 Cloudflare の Cron・Workflows・Pipelines・R2・Container・予算の挙動は未測定のままである。

### 予行で確認する失敗系（代表的な失敗コード）

| 失敗の種類 | 注入例 | 期待する失敗コード |
|---|---|---|
| Cron → Workflows の欠落・重複・失敗 | 予定分の Workflow を削除、同じ分に2件追加、状態を `FAILED`、開始/終了欠落、試行上限超過 | `missing_cron_slot`, `duplicate_cron_slot`, `unexpected_workflow_run`, `workflow_not_succeeded`, `incomplete_workflow_timing`, `workflow_retry_limit_exceeded` |
| Task の欠落・重複・失敗・子処理 | 予定の履歴を削除、同じ時刻に追加、WHEN 偽を `FAILED` 化、子実行を削除/重複 | `missing_task_slot`, `duplicate_task_slot`, `task_not_succeeded`, `missing_child_task_run`, `duplicate_child_task_run` |
| Stream の二重反映・差分・空起動 | 出力を2件に、期待キーを削除、`remaining_diff_rows=1`、空振り時起動1 | `stream_duplicate_output`, `stream_missing_output`, `stream_diff_remaining`, `empty_start_warehouse` |
| 再試行・停止復帰 | 再試行なし、再試行で二重反映、停止復帰記録なし、停止中実行1 | `missing_retry_evidence`, `retry_double_apply`, `missing_stop_recovery_evidence`, `stop_recovery_run_during_stop` |
| Pipelines → R2 → Pipe の欠落・重複 | R2 オブジェクト欠落、配信失敗、出力削除/重複、まとめ到着の未観測 | `missing_r2_object`, `delivery_not_delivered`, `ingestion_missing_output`, `ingestion_duplicate_output`, `coalesced_arrival_missing` |
| 部分失敗・空待機 | 成功済み部分の二重読込、`LOAD_FAILED` の未回復、空待機でエンジン起動/ Pipe 実行1 | `partial_failure_double_load`, `unresolved_load_failure`, `partial_failure_file_not_in_load_history`, `empty_idle_engine_starts`, `empty_idle_pipe_runs` |
| 費用停止・使用量 | 待機プール1、終了時稼働あり・隔離残り、停止秒数超過、停止後も稼働/リース、予算拒否理由なし、停止失敗の未検知/独立停止なし/通知なし、予算超過、使用量不一致、管理分未計上、請求目標超過、根拠なし | `warm_pool_not_zero`, `limits_end_not_idle`, `stop_delay_exceeded`, `stop_left_running_instance`, `stop_left_active_lease`, `missing_stop_scenario:*`, `budget_denial_not_verified`, `stop_failure_not_detected`, `missing_independent_stop`, `stop_failure_not_notified`, `budget_overage_exceeded`, `usage_reconciliation_mismatch`, `management_usage_not_included`, `billing_limit_exceeded`, `missing_billing_basis` |
| 撤去 | 残存資源1、確認カテゴリ不足、トークン未失効 | `teardown_residual_resources`, `teardown_resource_not_checked:*`, `teardown_tokens_not_revoked` |
| GC・CLONE・復元・再生 | GC 未完了・保存量不変、CLONE 共有行不可、復元不一致・旧セッション許容、再生上限超過 | `management_gc_not_completed`, `management_gc_storage_not_reduced`, `management_clone_unreadable`, `management_restore_mismatch`, `management_restore_old_session`, `management_replay_limit_exceeded` |
| 朝夜 p95 | 条件欠落、p95 超過、対数不足、時刻ずれ、サーバー計測なし、負荷エラー、並行数違い、配置なし、実測にローカル URL | `missing_p95_condition:*`, `p95_alone_exceeded`, `p95_load_exceeded`, `p95_pairs_insufficient`, `probe_outside_jst_window`, `missing_server_p95`, `load_errors_nonzero`, `load_concurrency_mismatch`, `missing_placement_colo`, `measured_p95_base_not_production` |
| 実測・合成の混同 | 由来不明、合成を `measured` に変更、実測なのにローカル環境・短い窓 | `invalid_provenance`, `measured_platform_not_cloudflare`, `measured_environment_not_isolated`, `measured_observation_too_short` |

手元で個別に試す場合は、ローカルの合成キャプチャディレクトリを `synthetic` のまま作り、1か所だけ壊して `collect` → `verify` を実行する。終了コード1と `failures[].code` が上表のどれかになることを確認する。実測の `measured` キャプチャを失敗注入の練習に使わない。

## 第6版の追加条件

配備・定期処理を有効化する前に停止・遅着分を含めて予約し、送信0の自走分も検算。処理入口での停止と撤去後の収束を別々に実証する。現時点で実行不可。 [3Fの条件照合](../measurements/stage-3f-registry.md)は両環境で必要。Cloudflareの本番検証・課金は保留。

## 第7版の追加条件

利用者送信0でも証明更新・バックアップを計上。独立先の通信回復だけで費用停止を解除しない。現行案で配備・有効化しない。 [3Fの判定](../measurements/stage-3f-exit.md#第7版の是正追跡)と証跡の版管理を適用する。本番検証・課金は引き続き保留。

## 第8.2版の追加条件

費用停止を伴う打切り後は同一配備を再開しない。専用環境を撤去し残存を照合。別主体の義務、次の責任者、予算・期限・精算時刻を引き継ぐ。 [第8.2版の判定](../measurements/stage-3f-exit.md#第82版の管理条件)を優先する。Cloudflare本番検証・課金は保留。

## 3Fの開始と受入

35単位の開始許可は07のローカル運転に限る。観測費とローカル時間を別管理する。[第8.2版の証跡手順](../measurements/stage-3f-controls.md)を適用する。Cloudflare本番検証・課金は保留。

[第8.2版の個人開発手順](../measurements/stage-3f-personal.md)に従い、開発者本人が開始と完了を別々に承認する。既存の受入範囲と製品要件を維持し、00a正式採取・Cloudflareの本番検証と課金は保留する。
