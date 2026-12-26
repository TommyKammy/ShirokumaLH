# 3B-05/01 保守専用ライフタイムの仕様とローカル検証

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) の **3B-05（R3-12）** と管理用 Container（3B-01）に対する Codex 指摘の修正 |
| 判定 | ローカル検証の対象範囲は合格（完了判定は Codex 担当） |
| 日時 | 2026-12-26 |
| 基点 | HEAD `dd713b6`。他担当の並行変更がある作業ツリーで、指定領域と本書だけを変更した |
| 環境 | macOS、Apple M3 Ultra。Cargo 1.97.1、Tokio、Axum、reqwest。実バイナリとループバックの模擬カタログを使用 |
| 対象外 | 実 Container / Durable Object / Cloudflare、TS 側の起動引数連携と実 Container 起動、実 Iceberg カタログ、実 R2 / S3、本番、コミット・デプロイ |

## 仕様

### 引数契約

- `--gc-http` 単独: 既存の外部経路として互換。独立寿命のタイマーは付けず、従来どおり動く。
- `--gc-http --max-lifetime <秒>` と `--gc-http --max-lifetime=<秒>`: 保守専用の独立寿命を有効にする。秒は1以上の整数を1回だけ受け付ける。
- 誤指定は待受・カタログ接続の前に終了コード2で拒否する。
  - 値なし、0、負数、小数、非数値、不明な追加引数、重複指定
  - `--gc-worker` / `--task-worker` への `--max-lifetime`
  - `--gc-http` より前に `--max-lifetime` を置いた形
- 通常サーバーの `--max-lifetime <秒>` と `--max-lifetime=<秒>` の既存契約は変えない。

### 寿命の開始と強制終了

- 保守モードの引数解析が終わった直後（プロセス起動から計測）にタイマーを開始する。
- 起動待ち（設定の読み込み、カタログへの接続・応答待ち、待受の準備）と、処理中（`POST /gc` の認証待ち、ロック待ち、clone / plan / sweep のカタログ・ストレージ処理）のどちらでも、期限到達時に進行中の処理を待たずプロセスを終了する。
- 終了は `lifecycle::Exit::LifetimeExpired.code()`（0）で行う。既存の Container の `restart=on-failure` で寿命による終了が再起動されない契約（[06b の記録](06b-local-containers.md)）に合わせる。
- 終了理由は秘密値を含めず stderr に `shirokuma-server: maintenance max lifetime reached after <秒>s; exiting` と出す。

### 変更したファイル

- `crates/server/src/main.rs`
  - 保守モードの引数を先頭のモード名と残りに分けて解析し、`--gc-http` にだけ任意の寿命を付ける。他の保守モードへの余分な引数は拒否する。
  - 寿命指定時は起動処理の前に独立した Tokio タイマーを開始し、期限で終了コード0のプロセス終了を行う。
  - 通常サーバーの引数処理と寿命の経路は従来のまま。
- `crates/server/src/lifecycle.rs`
  - 秒数の解釈を `lifetime_from_value` に共通化し、既存の `parse_args` の挙動は維持。
  - `parse_maintenance_args` を追加し、`--gc-http` の後ろの引数なし（`Ok(None)`）、単一の `--max-lifetime <秒>` / `--max-lifetime=<秒>`、誤指定の拒否を定義。
  - 引数解析の単体テストを追加。
- `crates/server/tests/maintenance_lifetime.rs`（新規）
  - 実バイナリの起動待ち、処理中、単独互換、誤指定拒否をループバックのみで検証する結合テスト。
  - macOS の初回バイナリ起動待ちと寿命の経過を混ぜないため、模擬カタログへの初回接続時刻（起動待ち到達）を記録し、そこから終了までを計測する。起動待ちへの到達は別の上限（20秒）で確認する。
  - 処理中の試験も、待受開始までを別の上限（20秒）、待受開始から終了までを測る。寿命の閾値は単純に緩和せず、1秒設定は接続時刻から500ミリ秒以上3秒未満、2秒設定は待受開始から1秒以上4秒未満で確認する。
  - `cargo fmt --all -- --check` の差分を解消するため、このファイルだけを `rustfmt --edition 2024` で整形した。
- `docs/measurements/3b-life.md`（本書）

`crates/server/src/gc.rs` は変更していない。TS 側の管理用 Container（`apps/warehouse/src/*`、`Dockerfile.maintenance`、テスト）と既存差分、計画文書、共通仕様書も変更していない。

## 検証記録

### 実行手順と結果

すべてローカル、合成データ、既存依存のみ。外部には接続していない（ループバックの模擬カタログのみ）。

| コマンド | 結果 |
|---|---|
| `rtk rustfmt --edition 2024 crates/server/tests/maintenance_lifetime.rs` | 対象ファイルのみ整形。`rtk rustfmt --edition 2024 --check crates/server/tests/maintenance_lifetime.rs` 合格 |
| `rtk cargo fmt --all -- --check` | 合格（差分なし。整形は実行せず検査のみ） |
| `rtk cargo test --offline --locked -p shirokuma-server --test maintenance_lifetime` | 1スイート **4件合格**（失敗0、6.75秒。起動待ち・処理中・単独互換・誤指定を実行） |
| `rtk cargo test --offline --locked -p shirokuma-server --test lifetime` | 既存回帰 **3件合格**（失敗0、6.59秒） |
| `rtk cargo test --offline --locked -p shirokuma-server --lib lifecycle` | **4件合格**（失敗0。既存の解析試験2件と保守用解析試験2件。テストコード変更前の確認） |

### 期待値と観測値

| 条件 | 期待値 | 観測値 |
|---|---|---|
| 起動待ちの寿命（`--gc-http --max-lifetime 1`） | 応答しないローカルカタログへの接続待ちに到達し（起動到達の上限20秒）、接続時刻から終了までが1秒設定に対して500ミリ秒以上3秒未満で終了コード0、stderr に寿命到達 | 合格。模擬カタログで初回接続時刻を観測し、接続直後にプロセスが終了していないことを確認。終了コード0、`maintenance max lifetime reached` を出力、接続時刻から終了までが500ミリ秒以上3秒未満 |
| 処理中の寿命（`--gc-http --max-lifetime 2`） | ローカル模擬カタログの初回 `/v1/config` で起動し（待受開始の上限20秒）、`POST /gc` の `plan` が次のカタログ要求で保留中でも待受開始から1秒以上4秒未満で終了コード0 | 合格。2件目のカタログ要求を観測して保留中、終了コード0、`maintenance max lifetime reached` を出力、待受開始から終了までが1秒以上4秒未満 |
| 既存経路の互換（`--gc-http` 単独） | 起動待ちに到達後、寿命タイマーなしで従来どおり待ち続ける | 合格。模擬カタログへの接続を確認してから500ミリ秒後も稼働中を確認し、試験側で停止 |
| 誤指定の拒否 | 12通りの誤指定すべてでカタログ接続前に終了コード2、保守ワーカーの起動なし | 合格。値なし・0・負数・小数・非数値・`=0`・追加引数・重複・不明引数・`--gc-worker`/`--task-worker` への寿命・順序違いを各々終了コード2で確認 |
| 既存サーバー寿命の回帰 | `--max-lifetime` の解析、シグナル停止、応答しないカタログの寿命終了が従来どおり | 合格。既存 `lifetime` 3件と `lifecycle` 単体4件が合格 |

### 未済・制限

- TS 側の管理用 Container が実際の起動引数に `--max-lifetime <秒>` を渡す連携と、その結合試験・実 Container の起動停止は本担当では変更・実行していない（並行する TS 担当の範囲）。本担当の Rust 側は `--gc-http --max-lifetime 60` の形を受け付ける。
- 実 Cloudflare Container / Durable Object / Wrangler、実 Iceberg カタログ、実 R2 / S3、実請求・停止通知は使っていない。`scripts/gc-contracts.sh` などのフル GC コントラクトは実行していない。
- 終了はプロセス全体を終了させるため、進行中の HTTP 応答・カタログ要求・ストレージ操作は完了を待たずに破棄される。これはハード停止の仕様であり、途中状態の回復は既存の台帳・再照合・再実行の契約に委ねる。
- 全体フォーマットは実行していない（対象ファイルの `rustfmt` と `cargo fmt --all -- --check` の検査のみ）。全テストスイート、コミット、デプロイも実行していない。完了判定は Codex 担当。
