# 3B-03 停止移送: 入口・実行の凍結

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) の 3B-03（停止移送と復元）のうち、停止点を揃えるための入口凍結 |
| 日時 | 2026-12-26 |
| 基準 | 着手時の HEAD `dd713b6`。既存の未コミット差分（3A と並行作業）には触れていない |
| 対象 | `apps/edge/src/freeze.ts`（新規）、`apps/edge/src/index.ts`、`apps/edge/src/task-workflow.ts`、`apps/edge/src/node/server.ts`、`apps/edge/src/warehouse/do.ts`、`apps/edge/test/freeze.test.ts`（新規） |
| 並行担当の領域 | `apps/edge/src/env.ts`、`apps/edge/src/account/do.ts`、`apps/edge/src/node/runtime.ts`、`apps/edge/src/gc-workflow.ts`（本担当では未変更） |

## 仕様

### 環境変数と共通エラー

- `ACCOUNT_MAINTENANCE_FROZEN` の値が文字列 `"1"` のときだけ凍結する。未設定、`"0"`、`"true"` などは通常運転。
- 凍結中の新しい作業は HTTP 503 と次の JSON で断る（既存のエラー本文と同じ形）。
  `{"code":"ACCOUNT_MAINTENANCE_FROZEN","sqlstate":"57P03","message":"The account is frozen for maintenance and does not accept new work."}`
- 共通モジュール `apps/edge/src/freeze.ts` は、判定 `isMaintenanceFrozen`、例外 `assertMaintenanceOpen`、`CoreFailure` を作る `maintenanceFrozenFailure`、HTTP 応答を作る `maintenanceFrozenResponse`、入口用の `maintenanceFrozenResponseFor` を提供する。

### 入口（Workers・ネイティブ）

- Workers の `apps/edge/src/index.ts` とネイティブの `apps/edge/src/node/server.ts` は、要求をアプリへ渡す前に凍結を判定する。
- 凍結中に通す HTTP は生存確認の `GET`／`HEAD` `/healthz` だけ。それ以外のパス・メソッド（認証、`/v1/sql`、`/v1/sessions`、MCP、アップロード、結果ページ、管理用の読み取りを含む）は、認証・Account DO・D1・ウェアハウス DO・エンジンに触れる前に 503 で断る。
- 断った要求は監査イベントを記録しない（新しい監査・セッション・書き込みを作らない）。通常時（変数が未設定・`0` など）の経路と応答は変えない。

### Task/Pipe

- `apps/edge/src/task-workflow.ts` は、開始時に凍結されていれば `task-tick` のステップを作らず `taskTick` を呼ばない。
- Workflow の再試行や、開始後に凍結へ切り替わった場合も、ステップのコールバック先頭で判定し直して `taskTick` を呼ばない。Task と Pipe の周期処理は `taskTick` の中にあるため、両方が止まる。
- Pipe の個別の実行や GC・Cron の停止は、並行担当の `gc-workflow.ts` と Account DO 側の判定に依存する（本担当の変更だけでは完結しない）。

### 門（WarehouseGateDO）と待機プール（WarmPoolDO）

- `WarehouseGateDO.fetch` は凍結中、`/placement` を除く入口（`/submit`、`/page`、`/profile`）を 503 で断り、門を開かない。
- `WarehouseGateDO` の新しい実行 RPC（`createTable`・`findCreated`・`alterColumns`・`streamSource`・`insertStep`・`reconcileData`・`executeQuery`）は凍結中に `ACCOUNT_MAINTENANCE_FROZEN` の `Outcome` エラーを返し、門やエンジンを作らない。
- 凍結中も停止・中断・停止通知・自動停止の経路は残す: `alarm`、`reconcile`、`abort`、`activeQueries`、エンジンの `stop`・`cancel`・`isRunning`・`profile` 相当の照会、Account の `instanceStop`・`gateInstanceStop`・`instanceRenew`・`storageAdded`。`reconcile` や `alarm` が起動を試みても、エンジン側のガードが実体の起動と待機プールからの引き取りを拒否する。
- `containerEngine` の `ensureRunning`／`adopt`、`containerPoolEngine` の `start`、`WarehouseGate` に渡すエンジンの `ensureRunning`／`adopt` は凍結中に拒否する。Account の `instanceStart` は凍結中に呼ばず、拒否の許可応答を返す（アカウント記録を増やさない）。
- `WarmPoolDO.claim` は凍結中に `null` を返し、`fill` は何もしない。`alarm` は新しい実体を起動せず、既に待機中の実体だけを `yield` の停止経路で止める（停止できなかった分は再開後の通常の判断で再試行する）。門からの `yield` と停止要求は凍結中も通す。
- `pool.ts`・`gate.ts`・`metered.ts` は本担当の変更対象外のため変更していない。凍結の判定は呼び出し側の `do.ts` と `freeze.ts` に置いた。

### 凍結前排出などの運用前提

凍結は緊急停止スイッチや実行中の処理の強制終了ではなく、新しい要求・起動を入口で止めるためのフェンスである。次を運用前提とする。

1. **凍結前の排出**: 通常の入口から新しい作業を止め、実行中の文・アップロード・複製・CTAS・ステージ書き出し・WAP などの未決着操作を終わらせるか、既存の `ABORT ALL QUERIES`／`ALTER WAREHOUSE ... SUSPEND` で中止・停止する。Warehouse を `SUSPENDED` にし、`SHOW LIMITS` で稼働 0・未決着なしを確認する（[Cloudflare 復元手順](../ops/cloudflare-restore.md) と同じ停止点）。
2. **プールと常駐処理**: 待機プールの実体を排出する（`WARM_POOL_SIZE=0` 側へ寄せるか、待機中の停止を待つ）。凍結中に `alarm` が来た場合は待機中の実体を止めるが、既に進行中の起動・停止はその完了を待つ。Task・Pipe の進行中の実行を終わらせ、GC を空にする。
3. **監査と台帳**: Account DO の監査キューと Pipelines の最後の反映を待ち、台帳・カタログ・物理ファイルの取得点を揃える。凍結中はログイン・SQL・監査記録も新しい要求として断るため、停止作業自体は凍結を有効にする前に済ませる。凍結中に停止の確認や障害対応が必要なら、独立した費用停止手段・管理経路を使う。
4. **有効化と解除**: 凍結は配備設定（Workers の変数変更・再配備、ネイティブの環境変数と再起動）で切り替える。既に実行中のネイティブ要求や、配備更新前の古い処理は新しい設定を見ないことがあるため、切替時は再起動と排出の完了を先に確認する。照合が完了するまで移送元・復元先の両方を凍結したままにし、解除後に新しい要求・プール補充・Task/Pipe・GC の重複がないことを確認する。
5. **停止側の経路**: 凍結中も `GET`／`HEAD` `/healthz`、DO の `alarm`・`abort`・`activeQueries`・`reconcile`、待機プールの `yield`、エンジンの停止・中断、Account の停止通知は通る。ただし入口の HTTP は `/healthz` 以外を断るため、これらは内部 RPC・既存のタイマー・管理経路から使う。

## 検証記録

### 追加した回帰試験

`apps/edge/test/freeze.test.ts`（12件）:

- `isMaintenanceFrozen` が文字列 `"1"` だけを凍結として扱うこと、凍結エラーの code/status/sqlstate、`/healthz` の `GET`／`HEAD` だけを通す入口判定。
- `TaskWorkflow` が凍結中の開始でステップを作らず `taskTick` を呼ばないこと、ステップ直前に凍結された再試行でも呼ばないこと、通常時は呼ぶこと。
- `containerEngine` が凍結中に `ensureRunning`／`adopt` を拒否し、`stop`／`cancel` を通すこと。`containerPoolEngine` が `start` を拒否し、`alive`／`stop` を通すこと。
- `WarmPoolDO` が凍結中に `claim`・`fill`・`alarm` で起動せず、待機中の実体だけを停止して補充しないこと。
- `WarehouseGateDO` が凍結中に `/submit`・`/page`・`/profile` を 503 で断り、新しい実行 RPC を `ACCOUNT_MAINTENANCE_FROZEN` で返し、門のストレージを触らないこと。停止側の `alarm` が呼べること。

### 実行結果

| 実行 | 結果 |
|---|---|
| `rtk proxy pnpm --filter @shirokumalh/edge exec vitest run test/freeze.test.ts` | 1ファイル・12件合格、失敗0 |
| `rtk proxy pnpm --filter @shirokumalh/edge exec vitest run test/freeze.test.ts test/app.test.ts test/node.test.ts test/lifecycle.test.ts test/limits.test.ts` | 5ファイル・76件合格、失敗0 |
| `rtk proxy pnpm --filter @shirokumalh/edge exec tsc -p .` | 本担当の変更ファイルに型エラーなし。並行担当が未コミットで追加した `test/warehouse-cost.test.ts` の型エラーだけが残る（本担当の対象外） |

### 未済・引き渡し

- 並行担当が実装する `env.ts`（`ACCOUNT_MAINTENANCE_FROZEN` の型）、`account/do.ts`（Account DO・サービス側の凍結判定と停止許可）、`node/runtime.ts`（ネイティブの Task/GC/プール・起動時の凍結）、`gc-workflow.ts`（Cron・GC Workflow の凍結）との統合確認は未実施。本担当は入口・TaskWorkflow・DO の防御を実装し、それらが入る前提の構造にしている。
- 実際の Cloudflare 配備・Wrangler・ネイティブのプロセス起動による凍結の通し確認は行っていない（ローカルの Vitest と型検査のみ）。外部アクセス・秘密・環境ファイル・依存追加・コミット・デプロイは行っていない。
- 完了判定は Codex 担当。凍結解除後の再開（プール補充、Task/Pipe、GC）と、移送前後の照合は 3B-03 の別作業で確認する。
