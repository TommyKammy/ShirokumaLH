# 2-05 取り込みの拡充のローカル検証

[段階2 の実装計画](../plans/stage-2.md) と [互換仕様 §9.8.1](../spec/snowflake-compat.md#981-ステージの拡充と自動取り込み2-05) に対応する。2026-12-23（日本時間）、基点 `c88a084` に 2-01〜2-05 の未コミット変更を含む作業ツリーで検証した。Node とローカルの Workers（wrangler dev）から Rust エンジン、Lakekeeper、SeaweedFS を使った。

**受け入れ条件 2 項目は両ローカル環境で合格。** 自動取り込みと重複防止、書き出した内容の読み戻しを確認した。

## 再現方法

[ネイティブ版のローカル依存サービス](../../deploy/native) の起動後、リポジトリのルートで実行する。ローカルの試験用資格情報を使い、試験ごとに異なるバケットを用意する。

```sh
LH_TEST=ingest bash scripts/stage-contracts.sh
LH_TEST=copy bash scripts/stage-contracts.sh
bash scripts/stage-contracts.sh
```

[2-05 の結合試験](../../apps/edge/test/ingest-contract.mjs)では、検出間隔を短縮した Node のタイマーと Workers の予定実行を使う。続く 2 本は既存の COPY とステージ転送の回帰試験。

## 受け入れ条件と確認範囲

- **ファイル到着と重複防止**。CSV と改行区切り JSON を自動で取り込む。監視の繰り返し、手動 COPY との前後両順で重複しない。停止中に置いたファイルは再開後に反映される。表やステージを同名で再作成しても、以前のパイプは新しい対象に書き込まない。
- **書き出しと読み戻し**。表と SELECT の結果を内部ステージに書き出し、直接参照と別表への COPY で照合する。NULL、空文字、区切り文字、引用符、改行、日本語、JavaScript の安全整数を超える整数を含む。行アクセスポリシーで除かれた行やマスク前の値を出力しない。
- **権限と復旧**。利用者ごとの `@~`、表 ID ごとの `@%t`、改名・再作成、親の USAGE を検査する。Storage Integration の許可先を狭めた場合や無効化時には既存ステージも拒否する。出力操作の再送でファイルを増やさず、WRITE 取り消し後の再送は拒否する。パイプ所有ロールからの権限取り消しで失敗を記録し、再付与後に再試行する。
- **外部着地と監査の追加確認**。結合試験とは別に、専用プレフィックス `landing/events/batch1.json` に下記 2 行を S3 API で直接配置した。両環境とも監視による反映後は 2 行を維持し、続く手動 COPY の追加対象は 0 件。ネイティブ版では定期監視前の照会が一度 0 行になった。LOAD_HISTORY の 1 ファイル、QUERY_HISTORY の成功、ACCESS_HISTORY の変更列 ID・C は同じ QUERY_ID で照合できた。

```jsonl
{"id":9007199254740993,"c":"着地"}
{"id":2,"c":"ok"}
```

ネイティブ版ではさらに、同じアカウントのエッジを再起動した。元の 2 行は増えず、別ファイルで `3 / after` を送ると合計 3 行になった。履歴には異なるファイルが 2 件だけ残り、手動 COPY の追加対象は 0 件だった。

本試験は着地ファイル以降を検証した。Cloudflare の実サービスでの Pipelines から R2 への配信、実際の cron 間隔、課金、長期運転時の履歴の増加は未測定。

## レビュー後の回帰確認

| 確認点 | 結果 |
|---|---|
| 数値と日時 | `123.4567`、`-0.0012`、`-9007199254740993` が同型の別表で一致した。DATE、TIME、TIMESTAMP_NTZ・TZ・LTZ は 1970 年以前と小数秒 6 桁を含めて照合した。 |
| CSV の表現 | `NULL_IF=('xx','A')` でも文字列の xx、A、NULL、空文字を区別できた。区切りと引用符が同じ設定や BINARY の直接書き出しを拒否し、ファイルを作成しなかった。 |
| ステージの直接参照 | 同じ場所にある `Events.CSV`、`events.csv`、`events.csv.bak` を区別した。11 列の 1 行と 1 列の 95,000 行を照会すると、空欄補完で 100 万セルを超えるため拒否された。 |
| 既存の転送と復旧 | 両環境で 1 GiB の PUT・LIST・GET と SHA-256 の一致を確認した。COPY の確定応答が失われた場合の再照合でもコミットと履歴は各 1 件だった。 |

書き出しは内部ステージへの非圧縮 CSV 1 ファイル、最大 16 MiB。直接照会は 1 文で 1 ステージの非圧縮 CSV、入力合計 16 MiB、20 万行、1,024 列、100 万セルまで。これらは PUT・GET の転送上限とは別に適用する。

## 関連試験

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` | 合格 |
| `cargo test --workspace` | 515 件合格、7 件無視 |
| `cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1` | 275 件合格、1 件無視 |
| `pnpm typecheck`、`pnpm test` | 型検査合格。388 件合格、10 件スキップ、1 件 TODO。スキップのうち契約試験 7 件は次のコマンドで両環境とも合格 |
| `bash scripts/contracts.sh` | 通常 530、OIDC 19、管理者 19 ステップで両環境が一致。Stream、Task、Resource Monitor、タグとアクセス履歴の回帰を含め合格 |
| `bash deploy/cloudflare/check.sh` | Warehouse と Edge のドライラン、D1 のローカル移行、アカウント復元が合格 |

## 自動取り込みの運用設定

[ステージの基本設定](1b-04-stages.md#運用設定)を用意する。実行中のパイプは 1 分ごとに監視対象になる。作成時に選んだウェアハウスと所有ロールを使うので、データ到着時の実行費用を見込み、停止したいときはパイプを一時停止する。

- **ネイティブ版**ではエッジの `SHIROKUMA_TASK_COMMAND` に `shirokuma-server` の実行ファイルを指定する。既存の Task タイマーがステージも監視する。内部ステージに PUT するか、専用の外部ステージにファイルを置く。
- **Workers 版**では Task の毎分の cron と `TASK_WORKFLOW` を使う。入力には [Basin Pipelines の R2 sink](https://developers.cloudflare.com/basin-pipelines/sinks/available-sinks/r2/) を使い、取り込み専用バケットの `landing/events` に非圧縮の改行区切り JSON を出力する。日付などのサブディレクトリもプレフィックスで検出する。監査用の `AUDIT_PIPELINE` とは分ける。出力先から管理表へは通常の COPY で反映する。Pipelines に管理データ、カタログ、監査領域の書き込み権限を渡さない。
- **Storage Integration** を使うときは、エッジに `STORAGE_INTEGRATION_ENDPOINT` と `STORAGE_INTEGRATION_REGION`、シークレットとして `STORAGE_INTEGRATION_ACCESS_KEY_ID` と `STORAGE_INTEGRATION_SECRET_ACCESS_KEY` を設定する。S3 互換の接続先はエッジとエンジンの両方から到達できる必要がある。初版は接続定義ごとに許可場所を管理し、エッジの専用資格情報を共有する。資格情報は着地バケットの一覧・読み取りのみに絞る。内部ステージ・管理表用の資格情報を設定しない。配布用 Compose では必要な設定をエッジの環境変数として渡す。

次は `lh-ingest-example` を専用バケットとする例。管理者が接続を定義し、利用ロールに必要な権限を付与する。パイプ所有者には対象スキーマの CREATE PIPE、親とウェアハウスの USAGE、対象表の INSERT、ステージの READ（外部では USAGE）、名前付き書式の USAGE が必要。外部ステージを作成する場合は CREATE STAGE と接続定義の USAGE も必要。

```sql
CREATE STORAGE INTEGRATION EVENTS_INT TYPE=EXTERNAL_STAGE
  STORAGE_PROVIDER='S3' ENABLED=TRUE
  STORAGE_ALLOWED_LOCATIONS=('s3://lh-ingest-example/landing/');
GRANT USAGE ON INTEGRATION EVENTS_INT TO ROLE LOADER;
```

対象データベース・スキーマを選択し、対象表 `EVENTS(ID BIGINT, C VARCHAR)` を用意した利用ロールで実行する。

```sql
USE WAREHOUSE WH;
CREATE STAGE EVENTS_IN URL='s3://lh-ingest-example/landing/'
  STORAGE_INTEGRATION=EVENTS_INT;
CREATE PIPE LOAD_EVENTS AUTO_INGEST=TRUE AS
  COPY INTO EVENTS FROM @EVENTS_IN/events/
  FILE_FORMAT=(TYPE=JSON) MATCH_BY_COLUMN_NAME=CASE_INSENSITIVE;
SHOW PIPES;
SELECT QUERY_ID, FILE_NAME, STATUS, ROW_COUNT
FROM INFORMATION_SCHEMA.LOAD_HISTORY WHERE TABLE_NAME='EVENTS';
```

監視を止めるには `ALTER PIPE LOAD_EVENTS SET PIPE_EXECUTION_PAUSED=TRUE`、再開には `FALSE` を使う。再開時には停止中に届いた対象も取り込む。入力側のファイルは削除しない。64 日の重複判定期間を過ぎたファイルを再検出しないよう、成功を確認したファイルを監視対象外に移す。1 回の選択が 1,000 ファイルを超えないようにプレフィックスを分割する。
