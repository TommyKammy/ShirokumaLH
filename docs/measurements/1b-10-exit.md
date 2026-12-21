# 1B-10 段階1Bの出口判定

2026-12-21（日本時間）。**段階1Bは合格。** [段階1Bの出口](../plans/stage-1.md#1bの出口)の3項目すべてを満たした。1A-03 の持ち越しのうち、朝・夜の認可遅延と正確な停止時刻は未確定。1B-01〜09 の各判定は同計画の冒頭にまとめている。[1B-09](1b-09-workbench.md) の Chrome 自動試験と1Aの利用者受け入れは別々に記録した。

| 項目 | 判定 | 根拠 |
|---|---|---|
| Time Travel と CLONE | 合格 | [計画06a](06a-catalog-clone.md) の registerTable 方式で、専用 Basin と R2 の回収後も複製先から共有行を読み取れた。 |
| 取り込み | 合格 | R2 の署名付き PUT、COPY INTO、SELECT を実行。SF1 全8表の行数とキー合計が一致。経過328.240秒。 |
| 段階1の文 | 合格 | [互換仕様 §9](../spec/snowflake-compat.md#9-sqlコマンド一覧)の「確認」欄がある1Bの29行すべてが可。 |

## 独立レビュー後の再判定

2026-12-21（日本時間）。**段階1Bの出口3項目はすべて合格。** 1B-01〜09 の受け入れ条件を再確認し、独立レビューで報告された P1 の2件と P2 の3件を修正して回帰試験を追加した。以下はローカルでの修正後の結果。Cloudflare の測定値は同日、修正前の実環境で取得したものを使い、再デプロイはしていない。

| 優先度・指摘 | 修正後に確認したこと | 回帰試験 |
|---|---|---|
| P1 R-01 JSON の小数 | 数値の原文から DECIMAL に変換する。NDJSON と外側配列の両方で `9007199254740991.11`、`123456789012345.67`、`1234567890123456.78`、`1.01` が一致。再送時の重複なし。 | [COPY](../../apps/edge/test/copy-contract.mjs)、[デコーダ](../../crates/engine/src/copy.rs) |
| P1 R-02 読み取り応答喪失後の GC | 応答喪失を模擬し、Gate・Account の再起動と停止失敗をまたいで保護を確認。管理対象の実体の停止成功後に対象の借用だけを解除し、回収を再開。後続・別実体・所有不明の借用は残る。Node では実際の子プロセスの停止と共有エンジンの論理停止を区別した。 | [再起動・移行](../../apps/edge/test/gc.test.ts)、[Node](../../apps/edge/test/node.test.ts)、[運用上の制約](1b-02-gc.md#読み取り応答を失った場合の復旧) |
| P2 R-03 SQL UDF での二重採番 | `diff(x) = x-x` による誤答を防ぐ。直接、算術式内、採番する関数経由の `NEXTVAL` 引数を予約前に `FEATURE_NOT_SUPPORTED` で拒否。通常の引数は0を返し、拒否後の最初の採番は開始値5。 | [シーケンスと関数](../../apps/edge/test/routines-contract.mjs) |
| P2 R-04 NDJSON の不正な UTF-8 | 行ごとにデコードする。中央行が `0xff` の場合、既定は文を中止、SKIP_FILE は3行中0件取り込み・1件エラー、CONTINUE は `PARTIALLY_LOADED`、3行中2件取り込み・1件エラー。保存値1と2、再送時の重複なし。 | [COPY](../../apps/edge/test/copy-contract.mjs) |
| P2 R-05 列変更直後の履歴 | データのスナップショットと列定義の公開履歴を別々に解決する。空表と既存行のある表で、ADD 直後の `AT(OFFSET => 0)` と CLONE、改名前後の時刻、後続 DML の直前を確認。現在のマスクに必要な列が過去にない場合、SELECT・CLONE はともに拒否。 | [履歴と複製](../../apps/edge/test/clone-contract.mjs) |

### 修正後の検証範囲

- Node と Wrangler で通常 SQL 530手順、OIDC 19手順、管理操作19手順の結果が一致。再起動後の AT／BEFORE、応答喪失後の再照合、CLI・MCP の再送を含む復旧試験にも合格した。
- Chrome で両構成の DDL 表示、過去照会、CLONE、DROP、UNDROP と各8件の WEB 監査記録を照合した。自動試験の結果であり、今回新たな人手での受け入れは実施していない。
- 両構成で GC 後に保存量が 5,610 → 2,244 バイトに減り、複製先の共有行は残った。各1 GiB の PUT／LIST／GET、COPY、MERGE、INSERT OVERWRITE、シーケンス、SQL UDF、結果の再利用とメタデータの試験も合格した。
- Rust の通常試験は437件成功、7件除外。WASI は229件成功、1件除外。依存境界、整形、Clippy の検査にも合格した。macOS のデバッグビルドで `__eh_frame` の大きさに関するリンカー警告が出た。
- 型検査と TypeScript 試験371件が成功（通常実行で10件スキップ、1件 TODO）。初回は Edge の日次稼働上限の試験がタイムアウトし、全体の再実行で2回連続成功した。

### 修正後のローカル SF1

両構成で PUT → COPY INTO → SELECT を再実行。各23ファイル、圧縮後317,572,919バイト、8表・8,661,245行。各ファイルの取り込み結果と各表の行数・先頭キー合計を元データと照合し、最終 LIST が空であることを確認した。他の検証も並行していたため、性能差の判定には使わない。

| 構成 | PUT 累計 | COPY INTO 累計 | SELECT 累計 | 経過時間 |
|---|---:|---:|---:|---:|
| Node | 5.245 秒 | 177.533 秒 | 1.024 秒 | 225.625 秒 |
| Wrangler | 5.393 秒 | 165.196 秒 | 1.048 秒 | 209.824 秒 |

### 再現方法

ローカルの Lakekeeper・SeaweedFS、Rust サーバー、Chrome を使用した。SF1 は `target/tpch/sf1` の Parquet 8表と DuckDB を使う。付属のヘッドレスブラウザが未導入のため、ブラウザ試験には端末の Chrome を指定した。

```bash
bash scripts/check-zero-deps.sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1
cargo build -p shirokuma-server
apps/edge/scripts/build-core.sh
pnpm typecheck
pnpm test
LH_TEST=copy bash scripts/stage-contracts.sh
for test in routines clone gc merge metadata; do LH_TEST="$test" bash scripts/gc-contracts.sh; done
bash scripts/stage-contracts.sh
CHROME_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" SHIROKUMA_BROWSER_TEST=1 bash scripts/contracts.sh
LH_TEST=sf1 bash scripts/stage-contracts.sh
```

## SQL の照合

段階列に 1B を含む行を確認欄の有無で集計し、測定記録へのリンクになっている「可」も含めた。§9.5 から §9.11 まで順に 7・4・2・9・3・1・3 行。§9.12 は内容欄だけなので、共通の INFORMATION_SCHEMA を含む5行は集計外。[1B-08](1b-08-metadata.md) で実行結果と再認可を確認した。

`cargo test -p shirokuma-sql` は classify 6、control 57、parse 27、sqlparser_coverage 1 の計91件合格。仕様書の確認欄はパースについての判定。本番で全構文を実行したという意味はない。

## ローカルでの予行

[過去時点の複製](../../apps/edge/test/historical-clone.mjs)では8を挿入後、9を追加したクエリ ID を指定し、AT は8と9、BEFORE は8と照合。BEFORE の版から複製して元表の保持期間を0日に設定し、元表を削除した。[回収試験](../../apps/edge/test/gc-contract.mjs)では既存の更新表・破棄表も含めて期限切れ、登録解除、ファイル削除を確認。Wrangler と Node の双方で保存量が5,610から2,244バイトに減り、現行表で2、複製で8が読めた。

[SF1 試験](../../apps/edge/test/sf1.mjs)は既存の tpchgen-cli の SF1 Parquet 8表を DuckDB でヘッダーなし gzip CSV に変換した。初回は1ファイル最大15万行、計63ファイル、圧縮後317,616,093バイト。直列で1ファイルずつ CLI で PUT、COPY INTO のファイル名・状態・読取行数・取込行数・エラー0件を確認して REMOVE。表ごとに SELECT の行数と先頭キー列の合計を元の Parquet と比較した。全列の値の突合や TPC-H クエリ性能の測定は対象外。

| ローカル構成 | 照合した行数 | PUT 累計 | COPY INTO 累計 | SELECT 累計 | 経過時間 |
|---|---:|---:|---:|---:|---:|
| Node | 8,661,245 | 12.221 秒 | 185.416 秒 | 1.130 秒 | 241.807 秒 |
| Wrangler | 8,661,245 | 12.565 秒 | 183.644 秒 | 1.197 秒 | 240.258 秒 |

経過時間はステージ作成後から最終 LIST まで。表の作成、CSV 変換、転送、取り込み、削除、照合を含む。両方ともデバッグビルドの Rust、Lakekeeper、SeaweedFS に接続。初回は別途、下記の本番用プログラムをローカル Wrangler で通し、回収後の保存量 2,244 → 1,122 バイト、登録解除1、削除6、全8表の照合、最終稼働0台を確認した。SHOW LIMITS の稼働は232秒、保存量は999,830,744バイト。計測プログラムの初回は PUT に未対応の操作 ID を付けて拒否された。PUT と REMOVE には操作 ID を付けず再試験した。

```bash
# 開発用カタログを起動し、target/tpch/sf1 に8表を用意してから実行
bash scripts/gc-contracts.sh
LH_TEST=sf1 bash scripts/stage-contracts.sh
```

現在の試験プログラムは1ファイル最大50万行に変更した。変更後のローカル再試験は[本番と同じ分割での比較](#r2-への転送と取り込み)に記載。

## 本番での確認手順

- 既存の Workers Paid アカウント内の新しい専用環境に限る。段階0と既存の OIDC 環境は変更しない。同時1台、日次900秒、保存1 GiB、追加費用目標は合計1米ドル未満。請求の強制上限ではない。試験用の短期資格情報は終了時に失効させる。
- [配布手順](../../deploy/cloudflare/README.md)に沿って専用 Basin の自動圧縮と自動期限切れを無効にする。管理用の GC と CLONE は同じカタログとバケットを使用。署名付き URL 用のバケットを分ける。利用者向けの既存環境には接続しない。カタログ接続は [Basin の認証手順](https://developers.cloudflare.com/basin-catalog/manage-catalogs/#authenticate-your-iceberg-engine) に従い、Iceberg REST の config に加えて、返された prefix で namespaces を取得できることを起動前に確認する。
- [専用プログラム](../../apps/edge/test/production-1b.mjs)は空の検証アカウントで実行する。Access 経由の HTTPS では SHIROKUMA_EDGE_URL、SHIROKUMA_TEST_HOST、SHIROKUMA_SQL_TOKEN、CF_ACCESS_CLIENT_ID、CF_ACCESS_CLIENT_SECRET を本人専用の環境から渡す。今回のような非公開の Service Binding 経由では、鍵付きプロキシを 127.0.0.1 に限定し、SHIROKUMA_EDGE_URL、SHIROKUMA_TEST_HOST、SHIROKUMA_SQL_TOKEN と SHIROKUMA_BINDING_KEY を使用する。実行中の案内に従い、専用の回収 Workflow だけを起動する。登録解除と削除の数、複製からの読み取り、保存量の変化を突合する。回収が失敗した場合は[1B-02 の復旧手順](1b-02-gc.md#再現と運用)を確認する。
- 終了後に稼働0台を確認し、専用の入口、配送経路、データ、各リソースと短期資格情報の撤去を照合する。

```bash
pnpm --dir apps/edge exec esbuild test/production-1b.mjs --bundle --platform=node --format=esm --outfile=dist/production-1b.mjs
node apps/edge/dist/production-1b.mjs --disposable-1b
```

## Cloudflare での実測

同一の有料アカウント内で専用リソースに限定した。Edge と Warehouse は公開ルートなし。CLI からは本人端末のループバックに置いた鍵付きの Wrangler プロキシからリモート Service Binding で Edge につないだ。GC と CLONE の管理処理は端末の専用プロセスを Cloudflare Tunnel と VPC Service で非公開接続した。制御は実 Worker・DO・Workflow、SQL は実 Container、カタログとデータは実 Basin・R2。管理プロセスをクラウドに常設する構成は未試験。

### 過去の照会と共有ファイル

- 専用 Basin は自動圧縮と自動期限切れを停止。行 8、9 を順に挿入し、2回目のクエリ ID に対する AT は 8 と 9、BEFORE は 8。BEFORE の時点を registerTable で CLONE した表は 8。元表の保持日数を 0 に変えて DROP した。
- 実 Workflow の回収結果は expired 0、unregistered 1、deleted 6、deferred 1。専用データバケット内の Parquet は 4 → 3（先の試行分2個を含む）。対象アカウントの SHOW LIMITS の storage は 2,244 → 1,122 バイト。回収後の SELECT でも複製先は 8。共有ファイルを残し、元表だけのファイルを回収できた。回収中に SHOW LIMITS と停止要求が 409 CATALOG_VERSION_CHANGED になったため、完了後に同じセッションから確認と停止を実施した。試験プログラムではこの競合時に限り状態の読み取りを再試行する。
- 初回は専用バケットの Object Read & Write を誤ってカタログにも使用した。config の取得だけでは不足を検知できず、名前空間一覧は 403、CREATE TABLE は UNKNOWN。専用の Admin Read & Write に切り替えて名前空間一覧を確認した。元の操作は RECONCILE 後も UNKNOWN で、GC は未確定操作を保護して待機。該当 Workflow を終了し、稼働0台を確かめ、残り時間を減らした別の専用 Account DO でやり直した。未確定操作の自動解消は確認していない。

### R2 への転送と取り込み

初回は R2 への PUT と LIST が成功した後、最初の COPY INTO が INTERNAL_ERROR「Cannot read the staged file」で失敗した。SHOW OPERATIONS は FAILED と RETRY_WITH_NEW_ID。実際の scratch イメージに /tmp がないことを確認した。/tmp を追加したイメージは Cloudflare で runtime image build failed になり採用しなかった。元のイメージのまま [Warehouse 設定](../../apps/warehouse/src/engine-env.ts)で TMPDIR に起動時に作成される /spill を指定した。同一ファイルを新しい操作 ID で再試行すると、読取5、取込5、エラー0、行数5、キー合計10となった。ステージを空にし、いったん停止した。

新しいデータベースと SMALL（standard-1）の Warehouse で試験した。日次稼働枠に合わせて1ファイル最大50万行に調整し、専用プログラムの取り込み部分を残り438秒で開始した（通常の空環境向けの事前条件は残り600秒以上。今回の再開時には400秒以上を確認）。計時範囲はローカルと同じ。DuckDB の変換と CLI の実行は利用者端末、署名付き PUT は R2 への直接転送、COPY と SELECT は Cloudflare Container。試験には合成データを使用した。

全構成で23ファイル、gzip 合計317,572,919バイト。23件すべて LOADED、読取数と取込数が一致しエラー0件、最終 LIST は空。8表合計8,661,245行で、各表の行数・先頭キー合計が元の Parquet と一致した。全列の値の照合や性能の合否基準は含まない。

| 構成 | PUT 累計 | COPY INTO 累計 | SELECT 累計 | 経過時間 |
|---|---:|---:|---:|---:|
| ローカル Node | 5.297 秒 | 167.084 秒 | 1.009 秒 | 212.740 秒 |
| ローカル Wrangler | 5.461 秒 | 167.824 秒 | 1.051 秒 | 213.769 秒 |
| Cloudflare | 26.885 秒 | 212.920 秒 | 15.718 秒 | 328.240 秒 |

| 表 | 行数 | 先頭キー合計 |
|---|---:|---:|
| region | 5 | 10 |
| nation | 25 | 300 |
| supplier | 10,000 | 50,005,000 |
| part | 200,000 | 20,000,100,000 |
| customer | 150,000 | 11,250,075,000 |
| partsupp | 800,000 | 80,000,400,000 |
| orders | 1,500,000 | 4,499,987,250,000 |
| lineitem | 6,001,215 | 18,005,322,964,949 |

## 1A-03 の持ち越し

[1A-11 の決定](1a-11-exit.md#対象範囲と持ち越し)に従い、[配置変更後の経路(2)](../ops/production-07-edge.md)を朝と夜に測る。各回で実配置、単独 p95 20 ms 以内、並行8本 p95 50 ms 以内を照合する。ローカルの暖機5対・測定20対で測定器を動作確認し、並行負荷780要求、エラー0件。実配置・遅延の判定には用いない。正確な停止時刻は未確定。待機プールと異常終了後の復帰は下記を参照。

## Cloudflare での途中経過

2026-12-21、日本時間。開始前のダッシュボードの当期従量課金表示は0ドル。既存アカウントに専用の R2 2個と Basin を作成し、compaction と snapshot expiration を無効化。専用 D1 に2件の migration を適用した。既存の Access 設定と OIDC 用 D1 は変更していない。

Worker、Warehouse、試験の呼び出し元はすべて workers.dev、プレビュー、公開ルートなし。試験用 Workflow から Service Binding で専用エッジと Warehouse に接続した。認可経路は測定専用のセッションを使用。カタログ設定前の最初の SELECT は HTTP 503 `catalog_not_configured`。起動4秒を記録し、停止後の稼働は0台。待機プール比較の母数から外した。

| 対象 | 観測結果 | 判定の範囲 |
|---|---|---|
| 経路(2)の予行 | 18:39、Edge NRT、Account DO KIX、門の DO NRT。暖機10対の後、単独20対のサーバー内追加時間 p95 は16 ms | 日本国内の別拠点。朝・夜の各1,000対と並行8本は未確認。 |
| 異常終了 | 18:45:33.821 に起動確認。専用 lite の試験用コピーだけで SIGKILL を1回送り、33.845 に monitor が終了コード137を報告。running は false。次の起動要求からヘルスチェック成功まで708 ms、alreadyRunning は false。停止後に Budget DO の稼働0件 | 実 Container の異常終了と次回起動を確認。利用者 SQL の再実行と自動再起動は測定していない。 |
| アイドル停止 | 設定60秒。起動要求の中で monitor を待った回は75秒で時間切れ。通知を非同期に記録した回も83秒後に running が true。どちらも明示停止。観測用コードを外した配布版は起動応答から85秒後の最初の状態照会で false | アイドル停止を確認。正確な停止時刻は保留。Container 一覧の状態も起動直後から inactive で、時刻の根拠には使えない。 |

実 Container の試験は SQL の待機プールとは別に、同じ検証用 Warehouse の管理経路で直列に実施した。この予行終了時の Budget DO の有効な稼働は0件、累積は 15.69 vCPU 秒・62.75 GiB 秒・502.02 GB 秒、超過見積もりは0ドル。台帳の値には実体の停止から稼働終了の記録までの遅れを含む。請求確定値は未確認。

カタログ設定後の SELECT 7 は待機0台で 1,287 ms、1台で 1,243 ms。各1回で差は44 ms。後者は事前に12秒待ち、ready 1台を確認してから計った。Budget DO のメモリ使用量はそれぞれ 63.08375 → 63.43875 GiB 秒、63.43875 → 66.8875 GiB 秒。各増分は 0.355、3.44875 GiB 秒。待機時間を含めた後者の使用量が多く、速度差の一般化はできない。待機を0に戻して稼働0台を確認した。

19:35 の予行は経路(2)で各10対の暖機後に100対。単独は Edge / Account / Gate の順に KIX / NRT / KIX でサーバー内追加時間 p95 が18 ms、並行8本は KIX / NRT / NRT で13 ms（追加304要求、エラー0）。門の配置が異なる。朝・夜の測定には含めない。

続いて19:36〜19:39 に同じ Warehouse を指定した。Edge / Account / Gate は両方 KIX / NRT / NRT。各100対の暖機後に1,000対ずつ測定した。

| 経路(2)のサーバー内追加時間 | p50 | p95 | p99 | 並行負荷の要求数 | 負荷のエラー |
|---|---:|---:|---:|---:|---:|
| 単独 | 6 ms | 14 ms | 29 ms | 0 | 0 |
| 並行8本 | 8 ms | 18 ms | 31 ms | 3,285 | 0 |

この時間帯の値はいずれも目標内。日本時間9時ごろと23時ごろの判定は保留。

## 回帰試験と撤去確認

- Edge と Warehouse の型検査は合格。Vitest は Edge 239件合格、3件スキップ、1件 TODO。Warehouse は57件合格。ローカルの GC 結合試験は両構成で 5,610 → 2,244 バイト、回収後の行 2 を確認。設定生成は VPC あり、既定で無効、バインディングなしの HTTP と不正な ID の拒否を確認。
- 終了時の SHOW LIMITS は稼働0台、最後の Account DO で441秒、保存977,307,343バイト。全試行を通した Budget DO は稼働0件、198.2903125 vCPU 秒、1,483.05725 GiB 秒、3,585.706 GB 秒。[台帳の係数](../../apps/warehouse/src/budget.ts)と今回の2サイズから逆算すると lite 413.061秒と standard-1 344.948秒、合計758.009秒。900秒以内。Container の超過見積もりは0ドル。Cloudflare の確定請求額は未確認。
- 専用接頭辞 `lh1b-jdbku69z` の4名前空間、12表を解除し、Basin を無効化。R2 はデータ119件、ステージ・結果1,877件を削除して空を確認し、2バケットを削除。Worker 3件、Workflow 2件、DO、D1、Container アプリ、レジストリの2タグ、Tunnel、VPC Service、専用 Access アプリ・ポリシー・サービス用トークンを撤去した。既存の All Workers は維持。今回 Pipelines は作成していない。
- R2 の専用ユーザートークン2件を失効し、それぞれ検証 API の HTTP 401 を確認。本人端末でのプロキシ、Tunnel、管理プロセスを終了し、一時資格情報を削除した。
