# 段階3F　個人開発での進め方

ShirokumaLH は公開リポジトリで進める個人の実験プロジェクト。**機能を一つ選び、最小の入力で問題を再現し、実装と回帰試験を一緒に進める。** 00aの正式採取を待たずに着手できる。

この方針を全11工程の開発に優先する。[第8.2版](stage-3f.md) は比較用に凍結した技術条件と正式判定の参照先。42単位と2,260条件から変更箇所に関係するものを選ぶ。正式判定の依存順、全件照合、管理票は日々の実装・試作の開始条件にしない。

## 開発の一巡

1. 既知の機能差から、期待する結果を一つ決める。既存テストや小さな合成データで現状を確かめる。差がなければ次へ進む。
2. 差があれば失敗するテストを加え、最小の変更で直す。不要な試作は捨てて作り直せる。試行ごとの計画改訂、承認票、別モデルによる審査は不要。
3. 関連するテストを再実行する。再現手順と制約はテスト名、コード、必要なら短いメモに残す。共有経路を変更したときは双方の環境に検査を広げる。原票や認証情報、個人データは公開しない。

### ローカルで始められる例

依存関係を取得済みなら、リポジトリ直下で必要な行だけ実行する。外部アカウント、専用OSユーザー、別媒体、採取台帳は不要。

| 変更対象 | 既存の回帰試験 |
|---|---|
| [03a SQLの機能判定](stage-3f/03.md) | `cargo test --locked --offline -p shirokuma-sql --test classify` |
| 03a 関数の実行と境界値 | `cargo test --locked --offline -p shirokuma-engine --lib compatibility_tests` |
| 03b CTASの型変換とParquet再読取 | `cargo test --locked --offline -p shirokuma-engine --lib ctas::tests` |
| [01d 走査の絞り込みと結果の一致](stage-3f/01.md) | `cargo test --locked --offline -p shirokuma-engine --test scan_pruning` |
| [03d 証拠のない更新競合を未確定と判定](stage-3f/03.md) | `cargo test --locked --offline -p shirokuma-engine --test recovery_resend basin_concurrent_update_without_proof_is_unknown` |

03dの再送を実際に検証する場合はローカルカタログが必要。未設定時に早期終了する試験を実績に数えない。

## 03a・03b　共通SQLエンジンで確認できる範囲

次の月別集計では、数値に変換できない行は集計に含まれない。2月は1件、3月は該当行がないためNULLとなる。

```sql
SELECT LAST_DAY(d) AS end_date, COUNT_IF(TRY_TO_NUMBER(v, 5, 2) > 0) AS n
FROM (VALUES (DATE '2024-02-27', '9.99'), (DATE '2024-02-29', 'oops'),
             (DATE '2024-03-01', '-0.50')) t(d, v)
GROUP BY LAST_DAY(d) ORDER BY end_date
```

| SQLと照合先 | 今回の実装と制限 |
|---|---|
| [日付と週番号の抽出](https://docs.snowflake.com/en/sql-reference/functions/year) | YEAR、QUARTER、MONTH、DAY、DAYOFMONTH、DAYOFYEAR、DAYOFWEEK、DAYOFWEEKISO、WEEK、WEEKOFYEAR、WEEKISO、YEAROFWEEK、YEAROFWEEKISO。DATE・TIMESTAMPからBIGINTを返す。NULLはNULL。[週設定](https://docs.snowflake.com/en/sql-reference/parameters#week-of-year-policy)は既定の WEEK_START=0、WEEK_OF_YEAR_POLICY=0 のみ。日曜はDAYOFWEEKで0、DAYOFWEEKISOで7。2021-01-03は2020年第53週。文字列からの暗黙変換は対象外 |
| [BOOLAND_AGG](https://docs.snowflake.com/en/sql-reference/functions/booland_agg)・[BOOLOR_AGG](https://docs.snowflake.com/en/sql-reference/functions/boolor_agg) | 真偽値と数値を集計。0は偽。NULLを除外し、空集合・全件NULLはNULL。OVER()・PARTITION BYに対応。ウィンドウ内の並び順・フレームと名前付きウィンドウは拒否 |
| [ADD_MONTHS](https://docs.snowflake.com/en/sql-reference/functions/add_months) | DATE・TIMESTAMPと整数月数。入力が月末なら移動先でも月末を維持。時刻は保存。非整数月数の丸めは未対応 |
| [NEXT_DAY](https://docs.snowflake.com/en/sql-reference/functions/next_day)・[PREVIOUS_DAY](https://docs.snowflake.com/en/sql-reference/functions/previous_day) | 前後の指定曜日をDATEで返す。英語の先頭2文字で判定し、入力と同じ曜日なら7日移動 |
| [ARRAY_COMPACT](https://docs.snowflake.com/en/sql-reference/functions/array_compact) | JSON配列の直下にあるnull要素を除去。入れ子内のnull・文字列の“null”・空文字・0は保持。SQLのNULLはNULL |
| [COUNT_IF](https://docs.snowflake.com/en/sql-reference/functions/count_if) | 真偽値を集計。OVER句も扱う。真の行がなければNULL |
| [TRY_TO_NUMBER・TRY_TO_DECIMAL](https://docs.snowflake.com/en/sql-reference/functions/try_to_decimal) | 文字列の符号、小数、指数を扱い、既定はNUMBER(38,0)。精度は1〜38、スケールは0〜精度未満の整数リテラル。丸め後の桁あふれや不正な文字列はNULL。書式モデルは未対応 |
| [IS_ARRAY](https://docs.snowflake.com/en/sql-reference/functions/is_array)・[IS_OBJECT](https://docs.snowflake.com/en/sql-reference/functions/is_object) | 半構造化値の種別を判定。SQLのNULLはNULL、JSONのnullは偽 |
| [ARRAY_SIZE](https://docs.snowflake.com/en/sql-reference/functions/array_size)・[ARRAY_REVERSE](https://docs.snowflake.com/en/sql-reference/functions/array_reverse) | JSON配列の要素数と逆順配列。null要素を保持。配列以外のVARIANTでは前者はNULL、後者はエラー。疎配列は未対応 |
| [OBJECT_KEYS](https://docs.snowflake.com/en/sql-reference/functions/object_keys) | オブジェクトの最上位キーをARRAYで返す。配列の順序に依存しないこと。上記5関数にJSON文字列を直接渡す場合は先にPARSE_JSONが必要 |
| [CHARINDEX](https://docs.snowflake.com/en/sql-reference/functions/charindex) | 文字列2引数と任意の正の整数開始位置。Unicode文字単位の1始まり。未発見は0、空検索語は1。BINARYは対象外 |
| [INSERT](https://docs.snowflake.com/en/sql-reference/functions/insert) | 文字列、位置、置換文字数、挿入文字列。1始まりの有効な範囲を要求し、末尾追加、長さ0の挿入、空文字による削除も可能。BINARYは対象外 |
| [SPACE](https://docs.snowflake.com/en/sql-reference/functions/space) | 非負整数個の空白。INSERT・SPACEでは1回の関数評価で生成する文字列の合計を16 MiBまでに制限 |
| [SQUARE](https://docs.snowflake.com/en/sql-reference/functions/square) | 数値をDOUBLEに変換して二乗。DECFLOATは対象外 |
| HOUR・MINUTE・SECOND | TIME・TIMESTAMPから時・分・秒の整数（BIGINT）を取得。NULLはNULL。秒未満は含めない |
| [TIME_FROM_PARTS](https://docs.snowflake.com/en/sql-reference/functions/time_from_parts) | 整数3引数と任意のナノ秒。負値と桁あふれを通算し、24時間で折り返す |
| [TIMESTAMP_FROM_PARTS](https://docs.snowflake.com/en/sql-reference/functions/timestamp_from_parts) | 整数6引数と任意のナノ秒。日付に繰上げ・繰下げを反映したTIMESTAMP_NTZ。DATEとTIMEを渡す形式は未対応。両FROM_PARTSともマイクロ秒で表せない端数を拒否 |
| [DATE_FROM_PARTS](https://docs.snowflake.com/en/sql-reference/functions/date_from_parts) | 整数3引数。月を正規化してから月初に日数を加算。0日や負の月を受け付け、結果は1〜9999年に制限 |
| [SPLIT](https://docs.snowflake.com/en/sql-reference/functions/split) | ARRAYとして扱い、空要素を保持。区切り文字が空なら入力全体を1要素にする |
| [STRTOK](https://docs.snowflake.com/en/sql-reference/functions/strtok) | 区切り文字集合で分割し、空要素を除いて1から数える。既定は半角空白と先頭。範囲外・NULL入力はNULL |
| [STARTSWITH](https://docs.snowflake.com/en/sql-reference/functions/startswith)・[ENDSWITH](https://docs.snowflake.com/en/sql-reference/functions/endswith) | 文字列の前方・後方一致。大文字小文字を区別。バイナリや照合順序指定は今回の検証対象外 |
| [TRY_TO_BOOLEAN](https://docs.snowflake.com/en/sql-reference/functions/try_to_boolean) | true/t/yes/y/on/1、false/f/no/n/off/0を大文字小文字を区別せず判定。その他はNULL |
| [TRY_TO_DOUBLE](https://docs.snowflake.com/en/sql-reference/functions/try_to_double) | 文字列の小数・指数・NaN・無限大をDOUBLEに変換。不正値・数値の桁あふれはNULL。書式指定は未対応。今回の対応範囲では前後の空白はASCIIのみ除去し、符号付きNaNはNULLとする |
| [LAST_DAY](https://docs.snowflake.com/en/sql-reference/functions/last_day) | DATE・TIMESTAMPから月末、四半期末、年末のDATEを返す。既定は月末。週末は未対応 |
| [DAYNAME](https://docs.snowflake.com/en/sql-reference/functions/dayname)・[MONTHNAME](https://docs.snowflake.com/en/sql-reference/functions/monthname) | DATE・TIMESTAMPから英語の3文字略称を取得 |
| [TRY_TO_DATE](https://docs.snowflake.com/en/sql-reference/functions/try_to_date) | 年月日（YYYY-MM-DD）と整数文字列に対応。整数は行ごとに秒・ミリ秒・マイクロ秒・ナノ秒を判定。年は1〜9999。不正な値はNULL。書式リテラルはAUTO、YYYY-MM-DD、YYYYMMDD、YYYY/MM/DD、MM/DD/YYYYに対応。AUTOの全形式には未対応 |
| [TRY_TO_TIMESTAMP](https://docs.snowflake.com/en/sql-reference/functions/try_to_timestamp) | TIMESTAMP_NTZ（マイクロ秒）。上記の日付形式、YYYY-MM-DD HH24:MI:SSと末尾の.FF3・.FF6、AUTOではT区切り・1〜6桁の秒未満・整数のエポック時刻にも対応。オフセット付き文字列や精度超過はNULL |
| [DIV0](https://docs.snowflake.com/en/sql-reference/functions/div0)・[DIV0NULL](https://docs.snowflake.com/en/sql-reference/functions/div0null) | 分母0は0。分母NULLは前者がNULL、後者が0。固定小数と整数はNUMBER(38,s)、sは分子のスケールに6を加え12まで、元が12超なら元を維持。端数は四捨五入し、38桁を超えたらエラー。浮動小数を含むとDOUBLE |
| [SPLIT_PART](https://docs.snowflake.com/en/sql-reference/functions/split_part) | 文字列と整数の位置を指定。0を先頭、負数を末尾からの位置として扱い、範囲外は空文字 |
| [ZEROIFNULL](https://docs.snowflake.com/en/sql-reference/functions/zeroifnull)・[NULLIFZERO](https://docs.snowflake.com/en/sql-reference/functions/nullifzero) | 数値のNULLとゼロを相互変換。小数の精度・スケールを保持。型のないNULLはBIGINTとする |
| CREATE TABLE AS SELECT | TIME・TIMESTAMP_NTZはマイクロ秒、UInt64の順位はBIGINTに変換。表現できない端数・範囲外の値はデータファイル書込前に拒否。タイムゾーン付き時刻列の保存は未対応 |

比較用に固定した[従来の互換性表](../spec/snowflake-compat.md)のCTAS対応範囲は変更前のもの。[関数試験](../../crates/engine/src/functions/compatibility_tests.rs)と[CTAS試験](../../crates/engine/src/ctas.rs)は、外部カタログを使わずに実行する。ネイティブのSQL API・Python経由の検証は末尾の手順を使う。

## どこまで確認するか

- **製品側で確認する**　SQLの結果と型、データ整合性、認可、監査、再送、破損時の挙動、復元、資源上限など、製品が提供する機能は残す。必要に応じてテスト用の利用者や障害を合成する。
- **利用組織に委ねる**　実組織の職務分掌、当番・承認者の配置、外部保管庫や予備機の調達、媒体・鍵の保管規程、災害復旧訓練、運用予算の承認は開発条件から外す。組織の実運用を用意して試す必要はない。
- **正式判定だけで行う**　目録の固定、独立確認、全試行の保存、統合候補の再試験、長時間運転、本人の受入を日々の試作と分ける。開発中のテスト結果を正式実績に転用しない。

[00aの個人用手順](../measurements/stage-3f-00a/operations.md) では、G82-07の開発証跡の復元を同一ディスクの別領域で確認できる。書込みと検算を処理で分け、同じ非rootユーザーで実行できる。ディスク故障時には証跡を失う可能性がある。失った世代の合格は持ち越さず、必要な範囲を再採取する。製品のバックアップ・復元試験とは区別する。

**00a正式採取は本人の明示承認まで保留。** Cloudflareの本番検証・課金・配備も別途保留する。

### ネイティブ版のSQL APIから保存結果を確認する

開発用のLakekeeper・SeaweedFSが起動済みで、Rust・Nodeの依存関係とPythonのpyarrowが利用できる場合に実行する。開発用の固定設定はローカル専用。既存のサービスを初期化しない。

```sh
cargo build --locked --offline -p shirokuma-server
CARGO_NET_OFFLINE=true apps/edge/scripts/build-core.sh
pnpm --filter @shirokumalh/edge build:node
uv run --offline --with pyarrow bash scripts/stage3f-native.sh
```

[試験](../../scripts/stage3f-native.py)は一時的なNodeエッジとエンジンを起動し、Pythonクライアントから専用DBに書き込む。別セッションで10列の値・Arrow型・論理型と空結果を照合する。1マイクロ秒未満の端数は保存を拒否し、失敗した表が公開されていないことも確認する。終了時に試験用DBとウェアハウスをDROPする。物理ファイルの即時消去、BI、Workers環境の検証は含まない。

### 01d　散在するキーの走査

同一列に対する肯定の `IN` と等値条件の `OR` を、Icebergに渡す際に個々の等値比較へ展開する。対象はスナップショットと列ID・型が一致するInt32・Int64・DATEで、同型の非NULLリテラルが最大32個。比較回数を抑えるための実装上の上限で、SQLの受付上限とは別。DataFusion側でも元の条件を再評価する。保護表は従来どおり利用者の条件でファイルを除外しない。

```sh
cargo test --locked --offline -p shirokuma-engine --test scan_pruning -- --nocapture
```

[走査試験](../../crates/engine/tests/scan_pruning.rs)の合成Parquetで、非負のキーに対する `ABS(K)` の全走査と同じ行を返すこと、データファイルの実読込バイト数が減ることを確認する。ファイルサイズ、圧縮、データ分布で削減量は変わる。

| 入力 | 全走査 | 絞り込み後 |
|---|---:|---:|
| 3ファイル、Kが1または201 | 5,127 B | 3,418 B |
| 3行グループ、300行中3行を抽出 | 2,985,656 B | 2,165,200 B |

測定値はテスト用ストレージで読み出したデータファイル分。カタログやマニフェストの読込量、実行時間、本番の課金量は含まない。日付の重複・NULL・統計欠落、改名、保護表も同じ試験で確認する。

ネイティブ試験では3回に分けて書き込んだ表を日付の集合で抽出し、2行の日付を訂正する。訂正前後の抽出結果と全6行のID・金額を照合する。UPDATE処理自体の読込削減はこの試験の測定対象外。

### 更新対象ファイルの絞り込み

UPDATE・DELETEのWHEREやMERGEのONに、上記の列で対象表を絞れる条件がある場合、同じスナップショットの統計から候補ファイルを選ぶ。元のファイル番号を維持し、候補内は行位置をずらさず読む。非該当行の再構成やコミット手順は従来どおり。保護表、単一ファイル、以下の最適化にも該当せず対象表に定数条件が伝わらない結合などは全候補を残す。

上の走査試験の `rewrite_candidates_keep_original_file_and_row_numbers` は、3ファイルの中央の1行を選ぶ各DMLの対象探索クエリを比較する。3種類ともデータ読込が5,277 Bから1,759 Bになり、ファイル番号・行位置・未一致の結合結果も一致した。該当なしの場合は0 B。候補選択に追加のメタデータ走査がある。ヒットしたファイルの再読込や書込みを含む総処理時間は未測定。ネイティブ試験ではDELETEとMERGE（更新・追加）後の全行も照合する。

### MERGEの等値結合

`MERGE INTO mart_sales t USING delta_sales s ON t.id=s.id` のように単一列同士を同じ整数型またはDATE型で比較する場合、ソース側を一度だけ評価する。先頭から読み、4,096行・Arrowのバッチ合計4 MiB・非NULLキー32種類以内で読み終えたときだけ、対象表側に候補キーの条件を加える。判定はバッチ単位なので、超過を検出した最後の1バッチ分は保持し得る。超過したら読み取った分と残りをつなげて、全候補との結合に戻す。複合条件・型変換・保護対象表ではこの処理を使わない。

NULLのキーは一致しない。元の外部結合で未一致の行と重複行を維持し、同一の対象行を重複変更すると文全体を取り消す。更新式・挿入式に含まれるCOALESCEもCASEに展開する。走査試験の `dynamic` は対象表側の定数指定なしで、107が一致、999が未一致となり、データ読込は5,277 Bから1,759 Bになった。

### PythonとApache Supersetで月別売上を照合する

ネイティブ試験の前提に加え、Python 3.11の専用環境にBI用パッケージを入れる。以下は依存関係をキャッシュ済みの場合。既存の環境にSupersetを混在させない。

```sh
bi=$(mktemp -d)/venv
uv venv --offline --python 3.11 "$bi"
uv pip install --python "$bi/bin/python" --offline apache-superset==6.1.0 pyarrow==18.1.0 sqlalchemy==1.4.54
uv pip install --python "$bi/bin/python" --offline --no-deps --no-build-isolation clients/bi
PATH="$bi/bin:$PATH" bash scripts/stage3f-native.sh --bi
```

[売上マート試験](../../scripts/stage3f_mart.py)は合成明細12,008件を500件ずつ投入する。うるう日・返品・数量が相殺される月を含む。日時か金額が不正な2件を除き、商品マスターと結合して月末・商品分類別にCTASする。Pythonの標準ライブラリで独立に計算した16行と、読取専用のPython接続で2行ずつ取得した明細数・純売上・数量・平均単価を照合する。

Superset 6.1.0から同じローカルSQL APIに接続し、6列を認識してデータセットと表形式のチャートを作成する。商品分類ごとに月数と純売上を集計し、元明細1件のUPDATEとマートのINSERT OVERWRITE後、同じ保存済みチャートを強制再取得して再照合する。PythonとSupersetにはマートのみにSELECTを許可した一時読取トークンを渡し、終了時に失効させる。

| 分類 | 月数 | 訂正前 | 訂正後 |
|---|---:|---:|---:|
| Books | 2 | 24.95 | 24.95 |
| Food | 2 | 9.45 | 10.35 |
| 日用品 | 12 | 233,790.00 | 233,790.00 |

検証範囲はローカルのチャートAPI応答まで。ブラウザでの描画、自動キャッシュ更新、多人数の同時利用、大きな金額でのBI側の小数精度は未検証。

### 100万明細の売上マートで更新と集計を測る

上のBI環境で `PATH="$bi/bin:$PATH" bash scripts/stage3f-native.sh --million` を実行する。[計測スクリプト](../../scripts/stage3f_million.py)は専用DBを作成し、連続するIDを5万件ずつ20回に分けて挿入する。IDの一意性と件数を検査。1行更新、1行削除、別表との等値結合による近接3行の金額訂正、月別・分類別集計、保存済みチャートの再取得の順に、予行1回と計測5回を実行する。同じ表を順次変更し最後に999,994行になる。毎回、月別・分類別60組の件数・数量・金額と、BIの分類別5組の件数・金額をPythonの整数セント計算と照合する。

ローカルmacOS arm64、Rust devビルド（CARGO_PROFILE_DEV_DEBUG=0）、Node、Lakekeeper、SeaweedFS、Python 3.11、Superset 6.1.0での開発用比較。共通スクリプトでエンジンだけを旧・新・新・旧の順に切り替えて毎回新規作成。各版10回の中央値、括弧内は最小〜最大、単位はms。

| 処理 | 0c3495e | dee5222 |
|---|---:|---:|
| UPDATE | 458.3 (422.1–500.7) | 465.5 (425.1–546.0) |
| DELETE | 461.5 (421.1–502.3) | 458.5 (408.6–493.0) |
| MERGE | 690.6 (644.5–751.0) | 492.9 (460.5–551.5) |
| Pythonからの集計 | 335.1 (320.3–349.8) | 336.8 (321.4–345.5) |
| Supersetからの集計 | 274.8 (261.6–289.6) | 267.1 (260.2–433.1) |

最初の4項目はPythonのexecuteからfetchallまでで、当該セッションの結果キャッシュは無効。Supersetは保存済みチャートのGETとデータのPOST（force=true）を含み、毎回更新後の明細表を直接集計する。2つの集計はSQLも返す行数も異なる。投入・検算・サーバー起動・画面描画は所要時間から除いた。

この配置でMERGEは中央値が28.6%短縮した。ほかの項目は測定範囲が重なり、速度改善とは判断しない。少数キーが狭い範囲にある単一クライアントの結果であり、キーの散在、統計の欠落、大規模差分、同時利用、本番環境で同じ短縮率を仮定しない。

### UPDATE・DELETEの再読込みとコミットを改善した後の再計測

同じ100万明細の `--million` で、旧版に一時的な区間計測を加えて調査した。5回の中央値で、該当行の再構成はUPDATE 4.7 ms・DELETE 2.1 ms。これに対し、対象ファイルの再読込みは54.3・53.5 ms、Parquetの生成・書込みは148.8・151.6 ms、スナップショット構築は119.6・113.2 msだった。各区間は別々に中央値を求めており、合計は応答時間と一致しない。

- 追記では親リストを再利用する。上書きでは生存ファイルのないマニフェストの読込みを省き、残りを最大8件並行で読み、リスト順を維持する。全件置換では古い削除済みエントリを引き継がない。
- 保護ポリシーがなく選択タスクが1件で走査上限もない場合、削除適用後、論理列への投影前のArrowバッチを保持。末尾まで取得した場合だけ同じ書込みで使う。再構成時に物理列IDで合わせるため、非公開の行UUIDを失わない。8 MiBまたは1,024バッチを超えた走査では再読込みに戻る。表全体やセッション間のキャッシュは作らない。
- 再計測でファイル再取得に相当する処理は0.3・0.5 ms、スナップショット構築は82.2・79.1 ms。依然として1行の変更でも該当ファイルを書き直す。次の候補はParquet生成とストレージ転送の切り分け。

一時計測を外し、同じローカル環境でRustエンジンを旧・新・新・旧の順に替えて計測。各版10回の中央値（最小〜最大）、単位はms。ホストに他の処理による負荷があり、前節の絶対時間とは直接比較しない。

| 項目 | 0ee3a64 | 0f0ee02 | 中央値の変化 |
|---|---:|---:|---:|
| UPDATE | 688.0 (616.6–802.0) | 477.4 (446.6–502.4) | −30.6% |
| DELETE | 684.8 (612.5–793.0) | 488.8 (444.5–569.5) | −28.6% |
| MERGE | 746.7 (675.8–802.4) | 547.3 (508.5–605.9) | −26.7% |
| Python集計 | 401.1 (382.7–601.3) | 402.0 (376.3–498.7) | +0.2% |
| SupersetチャートAPI | 348.1 (318.7–705.7) | 354.8 (326.4–416.1) | +1.9% |

この条件では書込み3種で計測範囲が分離した。集計・チャートAPIの改善は確認できない。各ラウンドの結果を照合し、3種の書込み結果がすべて反映されることを確認した。

### 100万明細で分析SQLとダッシュボードを検算する

上のBI環境に加え、[ブラウザ試験](../../clients/bi/tests/browser_evidence.mjs)が参照するPlaywrightとChromeを用意する。空の出力ディレクトリを指定する。

```sh
out=$(mktemp -d)
PATH="$bi/bin:$PATH" bash scripts/stage3f-native.sh --dashboard "$out"
```

[分析試験](../../scripts/stage3f_dashboard.py)は2024〜2025年の24か月×5分類に売上を分配する。部門マスタとの結合、月別集計、LAGによる前年同月差・増減率、直近3か月の平均、月内順位を1クエリで計算。全120組についてPythonの整数セント計算と照合した。増減率と平均のみ絶対誤差を0.000001未満とする。欠損月はなく、前年なしはNULL、最初の2か月の平均は存在する月だけで計算する。

ローカルのPythonから結果キャッシュを無効にし、予行1回後の5回の中央値は **789.55 ms**（778.02〜811.70 ms）。120行をCTASで保存し、読取専用の接続でSuperset 6.1.0から2つのデータセットを参照。明細の1行に1,234.56を加算し、月次表をINSERT OVERWRITEで再作成した。両時点とも同じ保存済みダッシュボードの3チャートをAPIとChromeで照合した。

| チャートと指標 | 訂正前 | 訂正後 |
|---|---:|---:|
| 100万明細から集計したHomeの累計売上 | 997,993.12 | 999,227.68 |
| 月次表から集計したHouseholdの年次売上差 | −0.21 | 1,234.35 |
| 2025年12月のHomeの売上順位 | 3 | 1 |
| 同月の前年同月比増減率 | −0.01% | +2.96% |
| 同月までの3か月移動平均 | 41,585.71 | 41,997.23 |

ログイン後、ダッシュボードへの遷移開始から全13行の分類名・部門名と値が表示されるまで、訂正前1,114 ms、訂正後853 ms。各1回、約100 ms間隔で確認。出力は `before.png`、`after.png`、`dashboard.json`。Supersetはローカルの一時環境で、実行後に終了する。

単独利用で訂正後の数値を確認する用途には使える。APIの強制取得後にブラウザで開いており、初回のキャッシュなし表示、開いたままの自動更新、同時利用の性能は未確認。12か月前の行を前年同月として扱うため、欠損月のある実データには月の補完か前年同月との日付結合が必要。

### Parquetの内部行IDを辞書化しない場合の比較

内部UUIDは行ごとに異なる。書込み先の物理スキーマと管理用フィールドIDで対象列を特定し、その列だけParquetの辞書化を無効にする。利用者の同名列や行IDのない旧表は設定を変えない。[符号化試験](../../crates/engine/src/dml/encoding.rs)ではParquetメタデータから辞書ページの有無を確認し、読み戻して全列を照合する。

```sh
CARGO_PROFILE_DEV_DEBUG=0 cargo test --locked --offline -p shirokuma-engine --lib dml::encoding -- --include-ignored --nocapture
```

ローカルのRust devビルドで、NULLを含む分類文字列・内部UUID・連番BIGINTの5万行を同じArrowバッチからメモリに書いた。入力生成を除き、予行1回後の6回の中央値。バイト数はこの実行例。

| 設定 | 生成時間 | ファイルサイズ |
|---|---:|---:|
| 従来の全列辞書化、非圧縮 | 59.37 ms | 2,560,229 B |
| 内部UUIDだけ辞書なし、非圧縮 | 44.95 ms | 2,510,094 B |
| 内部UUIDだけ辞書なし、Snappy圧縮 | 80.75 ms | 948,223 B |

生成時間を優先し、非圧縮のまま内部UUIDだけ辞書を外した。生成時間は24.3%短縮。Snappyを採用した場合の転送時間を含む優劣は未測定。

前節と同じ100万件の `--million` でエンジンを5a94b58・7a17488・7a17488・5a94b58の順に比較。旧版・新版とも10回の中央値（最小〜最大）、単位はms。別の開発作業とホストを共有しており、前節の値とは直接比較しない。

| 処理 | 変更前 | 変更後 |
|---|---:|---:|
| UPDATE | 360.8 (336.6–387.0) | 349.0 (323.7–361.7) |
| DELETE | 351.5 (333.3–377.9) | 344.8 (317.6–363.7) |
| MERGE | 390.0 (368.5–432.8) | 373.1 (345.9–404.6) |

実際の更新では中央値が1.9〜4.3%短くなった。各測定範囲に重なりがあり、短縮率の再現性は断定できない。

ストレージ転送を切り分けるため、別のローカル計測用ビルドで非圧縮の100万件を再実行した。1ファイル約2.62 MBで、16 MiBのバッファに収まる。書込み全体は `write_parquet_files` 内のプロパティ生成からwriter.close完了まで。転送区間は `UniformPartsWriter::close` 内の残りバッファの書込みとストレージ側のclose完了まで。その他は各試行で全体から転送区間を引いた値で、符号化・統計生成・メモリコピー等を含む。いずれもカタログのコミットは含まない。処理ごとに初回を除いた中央値、単位はms。

| 処理 | 試行 | 書込み全体 | 転送区間 | その他 |
|---|---:|---:|---:|---:|
| INSERT | 19 | 144.93 | 54.63 | 91.09 |
| UPDATE | 5 | 130.01 | 39.21 | 88.94 |
| DELETE | 5 | 133.03 | 44.31 | 88.19 |
| MERGE | 5 | 128.52 | 38.82 | 89.43 |

### 1,000万明細でのローカル実測（48f3c4c時点）

当時は同じBI環境で次を実行した。現行の同じコマンドは後述の集約先行・同時実行を含む。前節の100万件のダッシュボードと同じ列・24か月・5分類・3部門を使う。結果は一時ディレクトリの `dashboard.json`、`before.png`、`after.png`。既存の同名ファイルは上書きされる。

```sh
out=$(mktemp -d)
PATH="$bi/bin:$PATH" bash scripts/stage3f-native.sh --ten-million "$out"
```

[計測処理](../../scripts/stage3f_scale.py)と[分析・検算SQL](../../scripts/stage3f_dashboard.py)を参照。単独クライアントの合成データで、Rust devビルド、ローカルNode、Lakekeeper、SeaweedFS、Python 3.11、Superset 6.1.0を使用。5万件ずつ200回のINSERTは計70.451秒。全件数とIDの一意性を確認した。

| 処理 | 中央値 | 最小〜最大 |
|---|---:|---:|
| 結合・月次集計・前年比・移動平均・順位 | 6,492.00 ms | 6,482.08〜6,558.10 ms |
| UPDATE 1行 | 1,052.09 ms | 1,020.53〜1,059.85 ms |
| DELETE 1行 | 1,043.76 ms | 1,016.90〜1,070.59 ms |
| MERGE 近接3行 | 1,079.25 ms | 1,038.30〜1,132.60 ms |

予行1回後に5回、Pythonのexecuteからfetchallまで測定。結果キャッシュはPythonの当該セッションで無効。分析SQLは全120組を毎回照合。ダッシュボード検証後の同じ明細表で、各処理が異なるファイルに当たるように更新・削除・MERGEを順に実行し、毎回対象キーの金額と削除結果を確認。最後に再集計してPythonの独立計算と照合し、9,999,994行を確認した。

| Superset | 売上訂正前 | 訂正後 |
|---|---:|---:|
| 明細を分類別に集計するチャートAPI | 1,985.37 ms | 2,102.71 ms |
| 月次表で部門別の年次差を集計するチャートAPI | 72.27 ms | 69.87 ms |
| 月次表で12月の順位等を取得するチャートAPI | 90.84 ms | 69.07 ms |
| API確認後のChrome画面表示 | 733 ms | 627 ms |

APIはチャート設定のGETとデータのPOST（force=true）を含む。3チャートを順番に確認し、その後にログイン済みブラウザで全13行の表示を確認した。各時点1回で、画面の数値は初回アクセスの所要時間には使えない。明細と月次表ではクエリ内容が異なる。Homeの売上を1,234.56増やして月次表を再作成すると、12月の順位は3位から1位、前年同月比増減率は−0.0023%から+0.2946%に変化した。

| 処理区間 | Rustエンジン | Node | Pythonクライアント | Superset |
|---|---:|---:|---:|---:|
| 明細投入 | 155.4 | 227.1 | 120.7 | — |
| 分析SQL | 1,237.4 | 227.8 | 121.2 | — |
| チャートAPI | 955.4 | 229.5 | 121.8 | 386.6 |
| ブラウザ表示中 | 918.0 | 229.7 | 121.8 | 388.1 |
| UPDATE | 886.3 | 230.1 | 121.8 | — |
| DELETE | 884.7 | 229.9 | 121.8 | — |
| MERGE | 885.6 | 230.0 | 121.8 | — |

単位はMiB。各プロセスのRSSをpsで処理区間の開始時と約200 msごとに観測した区間最大値。実行ファイル名を照合し、観測スレッドの終了後に集計。予行を含み、瞬間的なピークを見落とす可能性がある。先行クエリで確保されたメモリも含むため、単独の操作で必要となる追加量には換算できない。各列の最大値の発生時刻は異なる。Chrome、Docker内のストレージ・カタログと子プロセスは集計対象外。

個人の定型BIでは、月次表の再作成後に参照する方法が実用的。全明細を読む複合分析は約6.5秒かかり、連続操作では待ち時間が出る。後続の比較ではファイル数を変え、コミットの組み立てに使う時間を分けて測った。

比較用に同じ実装で100万件の `--dashboard` を再実行し、分析SQLの中央値は731.65 msだった。1,000万件では約8.9倍。1,000万件の修正前後の実行で、売上訂正前・訂正後それぞれの表示13行が一致した。上の表にはRSSの実行ファイル確認と区間開始時の観測を追加した後の実行値を記載した。実測環境はmacOS arm64で、Linuxのプロセス名切詰め対応は模擬テストのみ。

### 1,000万明細でファイル数と結合順を変えた結果

[既存のGap分析](../measurements/stage-3f-exit.md)を踏まえ、表に登録済みでも実行できなかった日付関数と、未登録だったISO週など計13関数を上の表に追加した。変更前のローカルSQL APIで13式とも失敗を再現し、変更後は年境界を含むビューからCTASして再読込した。過去の70件とは母集団が異なるため、単純に引き算しない。

同じ24か月の売上マートをローカルで作り直す例。大規模試行を繰り返すとローカルのSeaweedFSで書込み可能なボリュームが尽きる場合がある。`--isolated` は最初の引数に指定する。Composeの `!override` 対応と取得済みの開発用イメージが必要。ループバックの空きポートを使い、終了時にこの試行の一時プロジェクトとボリュームを削除する。省略時は従来の開発スタックを利用する。

```sh
out=$(mktemp -d)
export PATH="$bi/bin:$PATH"
for rows in 50000 100000; do
  bash scripts/stage3f-native.sh --isolated --layout "$out/early-$rows" --batch-rows "$rows"
  bash scripts/stage3f-native.sh --isolated --layout "$out/join-$rows" --batch-rows "$rows" --join-first
done
bash scripts/stage3f-native.sh --isolated --ten-million "$out/bi"
```

`--join-first` は分析SQLだけを旧形に戻す。更新処理の比較にはエンジンも切り替える。計測では48f3c4cと8840fdf相当のエンジンに同じ一時ログを追加し、ローカルの別ポートに立てた同一の開発スタックで新100、新200、旧200、旧100の順に毎回新しいエンジン・表を使った。macOS arm64、Rust dev（デバッグ情報なし）、ローカルNode、Lakekeeper、SeaweedFS。合成データ、予行1回後に5回、中央値。ビルドや試験が同じホストで走った区間もあり、小差を順位付けに使わない。

#### ファイル単位の更新

連番IDを1回に10万行または5万行ずつ投入した。UPDATEは1行に0.01加算、DELETEは別の1行、MERGEは近接する3行に各1加算。各文の書換えは1ファイル。各巡でキーを検算し、6巡後の全行数とIDの異なり数はともに9,999,994。新エンジンでの事後検算では、両方の分析SQLとPythonの120組が一致した。

| ファイル数 | 処理 | Python往復 ms 旧 → 新 | コミット組立 ms 旧 → 新 | 組立時に読んだマニフェスト数 旧 → 新 |
|---:|---|---:|---:|---:|
| 100 | UPDATE | 902.27 → 676.06 | 205.08 → 13.34 | 100 → 1 |
| 100 | DELETE | 894.80 → 676.13 | 205.03 → 12.68 | 100 → 1 |
| 100 | MERGE | 937.86 → 714.69 | 203.64 → 12.72 | 100 → 1 |
| 200 | UPDATE | 1,077.35 → 634.64 | 401.76 → 14.44 | 200 → 1 |
| 200 | DELETE | 1,060.68 → 672.36 | 407.50 → 14.89 | 200 → 1 |
| 200 | MERGE | 1,100.80 → 705.11 | 398.26 → 16.11 | 200 → 1 |

ファイル数は未分割の走査タスク数で毎回確認した。コミット組立は `build_commit_inner` のメタデータ取得から戻り値の構築直前まで。カタログへの確定要求は含まない。変更対象のデータシーケンス番号が[マニフェストの範囲](https://iceberg.apache.org/spec/#manifest-lists)に入らない場合に本文の再読込みを省く。番号不明なら全候補を残し、最終的にパスと削除ファイル数を検証する。更新対象探索時のマニフェスト読取りは残る。差し引いた残りには探索、Parquetの読書き、カタログ確定、API往復などが含まれる。

#### 分析SQLとメモリ

| ファイル数 | 分類表との結合が先 ms | 月・分類別の集約が先 ms | エンジンの観測ピークRSS MiB 旧 → 新 |
|---:|---:|---:|---:|
| 100 | 6,436.82 | 2,450.70 | 987.4 → 331.0 |
| 200 | 6,504.62 | 2,487.03 | 944.2 → 227.6 |

分類キーが一意であることを確認し、1,000万明細を120組に集約してから部門を結合した。この時点ではマート専用のSQL変更。後述の自動最適化を導入する前の値。RSSは前節と同じ観測方法で、IDの一意性検査や旧SQLによる事後照合の前に測定。実行全体の最大値とは区別する。今回の点更新と分析には、観測メモリが小さく更新時間も同程度だった5万行単位を引き続き使う。

#### PythonとSupersetの同時実行（1,000万明細）

通常の開発用バイナリで5万行×200回の売上マートを作り直した。売上1行を1,234.56増額し、月次表を再作成した後に比較。Pythonは結果キャッシュを無効にし、明細から月次分析を再計算する。Supersetは同じウェアハウスに読取用の別接続を開き、保存チャートから全明細を分類別に集計する。毎回forceを指定し、全行を含む異なるID上限を付け、生成SQLと結果を照合した。

| クライアント | 単独 ms | 同時 ms | 中央値の変化 |
|---|---:|---:|---:|
| Python分析SQL | 2,510.28（2,505.14〜2,532.76） | 2,575.15（2,549.15〜2,722.66） | +2.6% |
| SupersetチャートデータPOST | 2,818.39（2,778.67〜2,878.06） | 2,959.50（2,882.10〜2,990.66） | +5.0% |

単独と同時の順序を交互に入れ替え、各1巡を予行として除外した後の5巡。中央値（最小〜最大）。Pythonの120組とSupersetの5分類を毎回独立計算と比較し、全件一致。両リクエストの重複は 2,575.15（2,549.15〜2,722.66） ms、両方が終了するまで 2,959.50（2,882.10〜2,990.66） ms。クライアントの待ち区間を測っており、エンジン内部の並列度、更新との競合、ダッシュボード画面の同時表示は未測定。

同時実行区間のプロセス別ピークRSS（MiB）は engine 361.2、superset 363.0、node 233.0、python 121.8。単独区間は engine 409.8、superset 395.0、node 233.0、python 121.8。どちらも先行する全ID検査やブラウザ表示後の値を含む。

別途、3チャート・全13行がブラウザに表示されるまでの時間は売上訂正前 747 ms、訂正後 613 ms（各1回）。画面表示前にチャートを取得済み。表示はウォーム状態で、上記の同時実行時のPOSTとは測定範囲が異なる。従来の `renders[].api_ms` は比較を維持するためチャート定義GETとデータPOSTの合計、`concurrency` は定義取得後のデータPOSTのみ。続けてUPDATE・DELETE・MERGEと月次集計を再検算した。

これらは個人開発のローカル検証。00a正式採取、Cloudflare本番検証・課金の判定には使わない。

### マニフェスト集約と分析SQLの自動最適化（1,000万明細）

比較の起点は `ee1a301`。前節と同じローカル環境で `--layout` に `--batch-rows 50000 --join-first` を指定し、同一SQL・200ファイルの表を毎回新規作成した。現在の `--join-first` は結合を先に書いたSQLを選ぶ。自動最適化を無効にする機能はない。旧動作の再測定には旧バイナリを使う。

| 計測時の変更 | 投入 秒 | UPDATE ms | DELETE ms | MERGE ms | 分析SQL ms | 分析中のエンジンRSS MiB |
|---|---:|---:|---:|---:|---:|---:|
| 変更前 | 77.46 | 805.42 | 825.85 | 859.25 | 7,338.73 | 891.3 |
| マニフェスト集約のみ | 84.31 | 445.74 | 435.54 | 488.19 | 7,123.46 | 889.3 |
| 集約＋分析SQL自動最適化 | 77.38 | 338.24 | 339.51 | 367.15 | 2,715.04 | 245.9 |

投入は各1回、各SQLは予行1回後の5回の中央値、RSSは約200 ms間隔の最大観測値。前節と同じ点更新・削除・近接3行のMERGEで、最終的に9,999,994個の一意なIDと120組の集計値を照合した。これらは実装途中の比較で、同時にビルドや試験が走った区間がある。分析の書換えは上記の更新文には適用されない。下2行の更新時間差を自動最適化の効果に含めない。投入は集約のみの試行で約9%長くなり、書込み側に追加の読取りコストがある。

#### 更新対象ファイルの探索

単一ファイルを追加する通常のINSERTで、末尾に条件を満たす単一エントリのマニフェストが15個並んだ時だけ、新しいファイルと合わせて1個にする。現行スキーマ・非パーティション・V2の範囲で、既存エントリのスナップショットIDと両シーケンス番号を継承する。Parquetや過去のスナップショットは変更しない。既存の表全体を再編成する機能はない。

投入直後（シーケンス200）を別途読み、表をロードした後に `scan().snapshot_id(...).select_all()` の生成から `plan_files()` の全列挙、パスの重複検査・件数加算までを計測。各回とも200ファイル・1,000万行。予行後5回の中央値で、変更前の200マニフェストが369.81 ms、集約のみの20マニフェストが46.64 ms。全件を列挙する場合のメタデータ取得コストを比較した。述語評価、Parquet読取り、カタログ確定は含まない。

#### 自動最適化の範囲

単一キーの内部等値結合で、左の結合キーと右の列を含む単純なGROUP BYが対象。左側でCOUNTと精度18桁以下の固定小数SUMを先に計算し、結合後に再集約する。右側の重複、未一致、NULLを含む試験で値と出力スキーマを確認した。外部結合、追加の結合条件、DISTINCT、浮動小数SUM、AVGなどは従来経路。コスト推定は行わないため、グループ数が明細数に近いケースの改善は保証しない。

[Gap分析](../measurements/stage-3f-exit.md)の関数互換性の課題から時刻処理を追加した。上表の時刻5関数は旧バイナリで失敗を再現し、変更後のローカルSQL APIでビューからのCTASと再読込みを確認した。過去の試験母集団での残件数は未集計。

#### Python・Superset・UPDATEの同時実行

前節の `--ten-million` に3者同時試験を追加した。1,000万行のPython計測は単独、読取2者、更新を含む3者とも `JOIN_FIRST` で、結果ファイルに `python_sql` を記録する。ダッシュボード用の月次表は引き続き手動で事前集約した `ANALYSIS` から作成する。下表の単独値は売上訂正後の `concurrency.solo` を使用。訂正前の `analysis_ms` とは別に測った。

- 同じウェアハウスの別セッションでPythonの分析、Supersetの保存チャートの全件集計、UPDATEを同時に開始する。更新は異なるファイル・分類のID 23と9,999,996を1文で各1.00増額し、影響行数2を確認する。
- 各読取りが更新前後いずれか一方と一致することを、Pythonの整数セント計算で検査する。Pythonは月・分類別の全120組、Supersetは全5分類が対象。両読取りが異なる版を観測してもよい。各コミット後に両方を再実行し、更新後の結果との一致を必須とした。
- Pythonは結果キャッシュを無効化。Supersetは明細の全行を含む異なるID上限を使って強制再取得し、生成SQLとキャッシュ状態を確認する。時間はクライアントから見た呼出しの重なりで、エンジン内部の同時実行数や更新中の画面描画を測るものではない。

複数試行に使ったローカルスタックでUPDATEが `INTERNAL_ERROR` となり、続く試行ではCREATE TABLEも失敗した。SeaweedFSにシステムログ用の書込み可能ボリューム不足が記録されたが、SQL失敗との因果関係は未確定。失敗試行は下表に含めていない。最終計測では試験専用スタックを作り直し、SeaweedFSの起動引数に `-master.volumeSizeLimitMB=256` と `-volume.max=16` を使用。通常の開発環境の設定は変更していない。

| 処理 | 単独 ms | 読取2者 ms | 更新を含む3者 ms |
|---|---:|---:|---:|
| Python分析SQL | 2,495.77 | 2,563.05 | 2,717.35 |
| SupersetチャートデータPOST | 2,814.63 | 2,978.28 | 2,953.30 |
| 2ファイルのUPDATE | — | — | 1,407.75 |

各モード予行1回後の5回の中央値。3者共通の重複区間は1,407.69 ms（1,234.67〜1,551.17）、全要求の終了まで2,953.30 ms（2,909.87〜3,020.57）。区間最大RSSはエンジン370.5、Node 174.8、Python 121.5、Superset 344.6 MiB。売上訂正前後の3チャート・13行の表示は648 msと589 ms（事前取得後、各1回）。

予行を含む6回とも両読取りが更新前、事後の再読取りはすべて更新後と一致した。並行中に更新後を観測する経路は合成結果で別途検査し、正常な4組を許容、片方の明細だけが変わった結果2組と事後の古い結果2組を拒否した。最後に点更新・削除・MERGEを6巡し、残り9,999,994行と月次120組を検算した。複数書込みの競合や長時間の安定性は未測定。次の性能調査では同じ2ファイル更新の単独実行を追加し、ファイル再読取りと同時実行の影響を切り分ける。

以上はローカルの合成売上マートによる開発試験。00a正式採取とCloudflare本番検証・課金は保留を継続する。

### 複数ファイルの更新と複数書込みの競合（1,000万明細）

比較の起点は `622ed0d`。これまでと同じローカル開発環境、5万行×200ファイル。試行専用のSeaweedFSは前節末尾と同じ容量設定を使用した。SQL互換性については、[既存のGap分析](../measurements/stage-3f-exit.md)にある関数登録と実行可否のずれを調べ、登録済みのCHARINDEX、INSERT、SPACE、SQUAREが旧版で実行エラーになることを確認した。上表の範囲で実装後、ローカルのビュー・CTAS・Python再読込みを検証した。過去の失敗件数とは個別に対応づけていない。

#### 単独での複数ファイル更新

ID 23、9,999,996の2行、次に3,000,123、6,500,123も含む4行で、各行の売上を1.00ずつ増額した。1文でそれぞれ2ファイル・4ファイルを更新し、件数と120組の集計を確認した。変更前バイナリに一時的な区間計測を追加したところ、予行1回後の5回の中央値は次の通り。各区間の中央値を足しても総時間とは一致しない。

| 更新対象 | 全ファイル列挙 ms | 対象行抽出まで ms | 再読込み計 ms | 再構成計 ms | Parquet生成・書込み計 ms | コミット組立 ms |
|---|---:|---:|---:|---:|---:|---:|
| 2ファイル | 52.75 | 64.95 | 98.00 | 9.34 | 258.85 | 14.41 |
| 4ファイル | 60.65 | 80.90 | 188.97 | 18.47 | 511.02 | 13.64 |

UPDATE・DELETE・MERGEは、保護ポリシーがなく取得行数の制限がない初回の適格な走査で、候補が4ファイル以下の場合に元の物理列を再利用する。各ファイルは8 MiB・1,024バッチ以内かつ末尾まで走査済みの場合に限る。4ファイルで最大32 MiB分のバッチを保持できる。これは再利用分の制限で、プロセス全体のメモリ上限ではない。UPDATE・DELETEの再構成と書込みは2ファイルずつ進める。一方が失敗しても同じ組の処理が完了してからエラーを返し、後続の組とコミットには進まない。

#### 分析SQLの対象拡張

従来の単一キーに加え複数キーの内部等値結合にも対応した。すべての左結合キーがGROUP BYにあれば、出力グループに対応する左側の集計結果は1種類となる。右側の重複によって同一の平均値が繰り返されても、MAXで元の平均を取り出せる。AVGは小数点以下の拡張と積算時の桁数を考慮し、精度14桁以下かつ非負スケールのDecimal128に限定した。MIN・MAXは整数、日付（Date32）、Decimal128が対象。キーの欠落、外部結合、浮動小数AVGなどは元の経路を使う。

性能比較には次の単一キーSQLを使用し、複数キーは重複とNULLを含むエンジン試験で検証した。

```sql
SELECT s.category, d.dept, s.sold_month, COUNT(*),
       AVG(s.net_sales), MIN(s.units), MAX(s.units)
FROM mart_sales s JOIN dim_category d ON s.category = d.category
GROUP BY s.category, d.dept, s.sold_month
ORDER BY s.category, s.sold_month
```

| 比較項目 | 変更前 ms | レビュー修正後 ms | 短縮率 |
|---|---:|---:|---:|
| 2ファイルのUPDATE | 544.95 | 419.75 | 23.0% |
| 4ファイルのUPDATE | 918.87 | 660.86 | 28.1% |
| AVG・MIN・MAXを含む分析SQL | 7,018.09 | 2,901.23 | 58.7% |

Pythonからの往復時間。予行1回を除き更新は各5回、分析は3回の中央値。分析結果は変更前後で120組とも一致し、独立に整数セントから求めた小数6桁までの平均、件数、最小・最大とも一致した。同一ホストでコンパイルや別試験が走った区間があり、性能保証には使わない。複数ファイルのエラー試験では、3つのINSERTで作成した各ファイルを順番にNOT NULL制約違反にし、いずれの失敗でも成功側の変更が公開されず、次の正常な文で3行とも更新できた。

#### Pythonの2書込みとSupersetの同時実行

上記のローカルBI用仮想環境を使う。単独性能比較と競合試験は別の表で実施した。

```sh
out=$(mktemp -d)
export PATH="$bi/bin:$PATH"
PYTHONPATH=clients/python:clients/bi/tests python3 -B scripts/test_stage3f_contention.py
bash scripts/stage3f-native.sh --isolated --contention "$out"
```

`contention.json` に予行を含めた各試行の結果と、検算に使った累積増額（セント）を記録する。2つのPythonセッションが各2行を1文で更新し、別の読取専用接続からSuperset保存チャートを強制再集計する。AはID 23と9,999,996に各1.00を加算、Bは同じ2行またはID 50,002と9,949,995に各7.00を加算する。別ファイル条件は計4ファイル・4分類。最初に各1回を予行し、以降は実行順を入れ替えながら各5回実施する。

- 毎回3リクエストのクライアント側の時間の重なりを確認する。サーバー内部の同時実行度は推定しない。
- Supersetの5分類の件数と合計は、成功した文を丸ごと適用した場合のいずれかの時点と一致することを要求する。2行中1行だけの反映は認めない。両書込み終了後に4行の値とチャートを再検算し、最後に月別・分類別の120組、総行数とIDの異なり数も照合する。
- SQLSTATE 40001の明示的な競合2種は実際の値を確認後に1回だけ再試行する。40003のうち、ローカルの `check_physical_write` が返す特定の保留メッセージだけを `pending_fence` として数え、自動再送しない。結果不明の一般的なエラーをこの分類に含めない。

| 競合条件（予行を除く各5回） | 成功した更新 ms | 保留メッセージまで ms | Superset POST ms | 3者の重なり ms |
|---|---:|---:|---:|---:|
| 同じ2行 | 830.87 | 807.86 | 2,794.03 | 807.86 |
| 別々の2ファイルずつ | 821.15 | 802.00 | 2,811.70 | 801.98 |

中央値。どちらも5回すべてで一方が成功し、他方は40003だった。Supersetは並行中に毎回更新前の値、再読込み時に成功した更新だけを含む値を返した。予行を含む12回でAが10回、Bが2回成功し、最終的にはID 23と9,999,996が各24.00増加した。全120組と1,000万個の一意なIDを照合した。初回から両方成功する場合と40001の再試行は実機で観測していない。

別ファイルでも同じ表の保留中のコミットが後続を止める。現状は同じ表への書込みを直列にするのが実用的。次は、確定要求の送信前に競合が判明した場合と、送信後に成否が分からなくなった場合を区別できるようにする。今回の値の検算だけで、結果不明の操作全般が再送可能とは判断できない。

00a正式採取とCloudflare本番検証・課金は引き続き保留。
