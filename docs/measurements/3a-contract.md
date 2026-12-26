# 3A-03 送信前 RECONCILE→FAILED 契約の結合回帰（仕様と検証記録）

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) **3A-03 未決着操作の復旧**（R3-06） |
| 日時 | 2026-12-26（UTC、ローカル実装・構文確認） |
| 版 | 作業基点 `dd713b6`。並行担当の未コミット差分を含む作業ツリー上で、指定領域だけを変更 |
| 環境 | macOS（Darwin 27.2.0 arm64）、Node v26.13.0、Python 3.9.6 |
| 条件 | 合成データのみ。Wrangler・native の両エッジ実行は依頼者が実施するため、本書では開始していない |

## 1. 実装確認と契約

修正前のテスト期待値を合わせる前に、作業ツリーの以下を読み取りで確認した。

- `crates/adapters/cloudflare/src/account/recovery.rs` の `reconcile_operation`
  - 保存済み INSERT があり、`data_intents` がなく、台帳が `RUNNING` で、子要求がすべて `Unsent`/`Cancelled`（子なしを含む）の場合は送信前と証明できる。`fail_before_send` と `release_lease` を行い、`operation_rows` で `FAILED` を返す。
  - `data_intents` がある場合は状態を変えず `reconcile_data` を返し、JS 側の物理照合結果で `COMMITTED` / `FAILED` / `UNKNOWN` を確定する。
  - `pending_columns` があり、台帳が `RUNNING` の `SchemaChange` で子要求がない場合は、送信前として `fail_before_send`、カタログの pending 列変更放棄、`pending_columns` 解放を行い `FAILED` を返す。
- `crates/adapters/cloudflare/src/account/insert.rs`
  - `InsertAction::Prepared` / `PreparedStatus` は未送信の子要求を作るだけで、送信境界は `Claim`（`claim_send` と `data_intents` の同一記録）である。したがって prepared 子要求のみの停止は未送信を証明できる。
  - `admit_insert` の同一操作 ID 再送は既存台帳の状態を返し、未決着の `RUNNING` なら従来どおり `durableWrite` が claim・送信へ進める。`FAILED` 確定後の再送は記録済み結果を返して拒否される。
- `apps/edge/src/account/service.ts`
  - `durableWrite` は `FAILED` 結果を `writeOutcome` 経由で同じエラー（`COMMIT_CONFLICT`）として返し、`durableColumns` は確定済み操作の記録済みエラーを再送へ返す。
  - 物理送信後の再照合は `physical.reconcileData` の証跡で確定し、保存量を加算・隔離を解放する。

### 結合回帰で固定する契約

| 対象・停止点 | 再照合（`ALTER OPERATION ... RECONCILE`） | 同一操作 ID の再送 | 格納量・隔離 | 物理行 |
|---|---|---|---|---|
| UPDATE / DELETE / INSERT SELECT の `child`（未送信の prepared 子要求、`data_intents` なし） | 初回 `FAILED`、反復も `FAILED` で不変 | 2 回とも `COMMIT_CONFLICT` で拒否、台帳は `FAILED` のまま | `storage`・`quarantined_storage` は再照合前後・再送前後で不変（漏れなし） | 更新・削除・挿入とも 0 件の変化。物理 Parquet の行 ID と行数を不変で照合 |
| UPDATE / DELETE / INSERT SELECT の `claimed`（`Claim` 済みの `data_intents` あり、未送信） | `FAILED`、反復不変 | 2 回とも `COMMIT_CONFLICT` で拒否、台帳 `FAILED` | `quarantined_storage` が `released > 0` だけ減少し、`storage` も同じ `released` だけ減少。再送後も不変 | 元の行数・内容のまま |
| UPDATE / DELETE / INSERT SELECT の `sent` / `admin`（送信済み・証跡照合） | `COMMITTED`、隔離を解放し、`storage` はコミット加算と隔離解放で差引 0 | `sent` の並行再送は記録済み影響行数を返す | `quarantined_storage` 減少 `> 0`、`storage` は不変 | ちょうど 1 回だけ反映された行数・行 ID |
| 新規 `child_resend`（UPDATE / DELETE / INSERT SELECT。`child` で停止後に再照合せず再送） | 再照合は `COMMITTED` を返す | 同一操作 ID の 2 回の再送が 1 回だけコミットし同じ影響行数を返す | `quarantined_storage` は不変、`storage` はコミット分増加 | ちょうど 1 回反映。物理行 ID・行数は再送成功ケースとして照合 |
| 列変更の `BEFORE`（受付直後、`claim_columns` 前） | `FAILED`、反復不変 | 2 回とも記録済み `CATALOG_VERSION_CHANGED`、台帳 `FAILED` | `storage`・`quarantined_storage` は不変 | スキーマ・行・物理スナップショット不変 |
| 新規列変更 `RESEND`（`BEFORE` 相当で停止後に再照合せず再送） | 再照合は `COMMITTED` を返す | 2 回の再送が 1 回だけ公開し、同じ操作 ID の結果を返す | `quarantined_storage` は不変 | 追加列が公開され、既存行・物理行 ID は不変 |

- 失敗系では `ALTER OPERATION ... RECONCILE` の初回・反復、再送前後の `SHOW OPERATIONS ID`、再送拒否後の再照合を確認し、単なる成功応答ではなく終端状態まで検査する。
- 成功系（`sent` / `admin` / 各 `*_RESEND`）でも、保存量の差引と物理行数を別に確認する。
- `scripts/contracts-row-ids.py` は停止点を読み替えず、`fixture["table"]` の実際の停止点名（`RID_UPD_CHILD` / `RID_UPD_CHILD_RESEND` / `RID_DEL_*` / `RID_SELECT_*` 等）をそのまま行 ID 検証へ渡す。
  - `crates/engine/tests/dml/row_ids.rs` が再開時判定で UPDATE / DELETE / INSERT SELECT の `CHILD` を未公開、`CHILD_RESEND` を公開として区別し、コミット 0・物理行不変と 1 回反映を照合する。SELECT の停止時 prepared 判定には `CHILD` と `CHILD_RESEND` を含める。
  - UPDATE の statement snapshot 期待値へ失敗 `child`（未記録）と成功 `child_resend`（記録済み）を追加した。
  - INSERT SELECT の `CHILD` は proof なし、`CHILD_RESEND` は再送後 proof 1 回を検査する。
  - 列変更は `BEFORE` を両フェーズで未送信（プロパティなし・claim 0）、`RESEND` を停止時未送信・再開後 claim 1 として検査する。

## 2. 変更範囲

変更は指定領域と本書のみ。既存差分・計画・共通仕様書・Rust/Edge 本体・依存は変更していない。

- `apps/edge/test/insert-contract/insert-select.mjs`
  - `child` の期待を `FAILED` に変更し、再送拒否・`COMMIT_CONFLICT`・保存量不変・再照合反復を追加。`CHILD_RESEND` ケースを追加。
- `apps/edge/test/insert-contract/update.mjs`
  - 同様に `child` を `FAILED` に変更し、再送拒否・保存量不変・反復を追加。`child_resend` ケースを追加。
- `apps/edge/test/insert-contract/delete.mjs`
  - 同様に `child` を `FAILED` に変更し、再送拒否・保存量不変・反復を追加。`child_resend` ケースを追加。
- `apps/edge/test/insert-contract/columns.mjs`
  - `BEFORE` の再照合を `FAILED`、再送を `CATALOG_VERSION_CHANGED`、終端 `FAILED`、スキーマ・行・保存量不変に変更。`RESEND` ケースを追加し、既存 `ADD` 等の挙動は維持。
- `apps/edge/test/insert-contract/driver.ts`
  - 新規ケース（`RID_COL_RESEND`、`RID_UPD_CHILD_RESEND`、`RID_DEL_CHILD_RESEND`、`RID_SELECT_CHILD_RESEND`）のプローブ対応を追加。
- `scripts/contracts-row-ids.py`
  - 停止点を偽らず実際の点名を渡し、proof 回数、列変更の claim/property 期待、statement snapshot 期待を更新。
- `crates/engine/tests/dml/row_ids.rs`
  - 未公開の `CHILD` と再送公開の `CHILD_RESEND` を停止点ごとに区別して照合。
- `docs/measurements/3a-contract.md`（本書）
  - 仕様と検証記録を記載。

## 3. ローカル検証記録

以下の構文・差分検査だけをローカルで実行した。エッジ（Wrangler / native）の起動、実エンジン、Rust 試験、`scripts/contracts.sh` は実行していない（依頼者が両環境で実行する）。

| コマンド | 結果 |
|---|---|
| `rtk node --check apps/edge/test/insert-contract/insert-select.mjs` | 成功 |
| `rtk node --check apps/edge/test/insert-contract/update.mjs` | 成功 |
| `rtk node --check apps/edge/test/insert-contract/delete.mjs` | 成功 |
| `rtk node --check apps/edge/test/insert-contract/columns.mjs` | 成功 |
| `rtk node --check apps/edge/test/insert-contract/probe.mjs` | 成功 |
| `rtk node --check apps/edge/test/insert-contract/driver.ts` | 成功 |
| `rtk python3 -m py_compile scripts/contracts-row-ids.py` | 成功 |
| `rtk git diff --check -- apps/edge/test/insert-contract scripts/contracts-row-ids.py` | 成功（空白エラーなし） |

### 期待値と未確認

- 上記のとおり、失敗系は「初回 `FAILED` → 反復同一 → 再送拒否 → 再照合同一 → 保存量・物理行不変」、成功系は「同一 ID 1 回コミット → 再送同一結果 → 保存量加算・隔離不増 → 物理行 1 回反映」を期待値として検査する。
- 両環境（Wrangler と native）の実実行、`scripts/contracts.sh`、`scripts/contracts-row-ids.py` を使う実ログ再生（`statement_snapshots` と `physical_row_ids_at_recovery_boundaries`）は未実行。依頼者の実行結果で最終確認する。
- GC 完了、リース解放後の別操作、Wrangler/native 間の出力一致は今回の変更だけでは実測していない。
