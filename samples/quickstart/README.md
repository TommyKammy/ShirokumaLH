# 手元で試す ShirokumaLH

Docker上にPostgreSQL、Lakekeeper、SeaweedFSを起動し、ホスト上のRustエンジンとNode Edgeを通じてIcebergを操作します。デモは一回完結型で、終了時に専用Composeプロジェクトとデータを削除します。Cloudflare、Snowflake、外部アカウントの設定は不要です。

4工程を固定版でまとめて確認する場合は[プレビューの手順](PREVIEW.md)を使います。以下は個別に試す手順です。

## 初回の準備

macOSまたはLinuxのローカルDocker環境で、Git、make、Bash、curl、OpenSSL、Docker Compose v2.24.4以上（!override対応）、rustup、Node.js 24、pnpm 12.23.0、uvを用意します。RustのリンクにはmacOSのCommand Line ToolsまたはLinuxのビルドツールが必要です。Dockerを起動し、コンテナから共有可能なホームディレクトリ配下にcloneしてください。起動前に設定ファイルの読取りを検査します。初回は依存パッケージ、Python 3.11、コンテナイメージの取得とRustビルドがあるため、ネットワークと十分な空き容量が必要です。

```sh
git clone https://github.com/TommyKammy/ShirokumaLH.git
cd ShirokumaLH
make demo
```

未マージの開発版を試すときは対象ブランチのルートで make demo から実行します。コマンドは順に実行してください。

## 結果の読み方

1. 合成売上1,000行を作成します。97の倍数の行には金額のNULLがあります。
2. 更新前にCLONEとStreamを作成します。UPDATEでID 1を1セント、MERGEでID 2を5セント増やします。
3. DuckDBで独立に更新した期待表と、更新前後の全行（id、category、cents）と区分別の件数・合計を照合します。合成例の区分1は更新後85,996セントです。
4. CLONEとTime Travelで元の値、Streamで旧行2件と新行2件を確認します。最後に `PASS Quickstart demo` と表示され、終了コード0なら成功です。SQLの変更は [quickstart.py](../../scripts/quickstart.py) で試せます。

```sql
SELECT category, COUNT(*), SUM(cents)
FROM sales GROUP BY category ORDER BY category NULLS LAST;
```

## 再送試験と任意の実データ

- `make demo-test` は同じ合成例に通信断を追加します。カタログへの確定直後、応答を保留してクライアント接続を閉じ、別の要求IDと同じ操作IDで再送します。エンジンとEdgeは停止しません。7セントの加算が1回だけであり、確定記録も1件であることを確認します。
- `make demo-tlc` は[NYC TLC Yellow Taxi](https://www.nyc.gov/site/tlc/about/tlc-trip-record-data.page)の2019年1月分（約105 MiB）を取得し、[既存の固定ハッシュ](../../scripts/stage3n_tlc.sha256)を検証します。原本先頭10,000行の行番号、支払区分、金額をセントに丸めた3列を使用します。変更は合成です。全列一致とはこの3列の値を指します。元の19列の検証と利用条件は[3N-01](../../docs/measurements/stage-3n-01.md)を参照してください。原本・個別行をリポジトリに含めません。
- `make demo-clean` はハッシュが一致するデモ専用の原本キャッシュ `target/lh-quickstart/01.parquet` を削除します。Rust成果物、依存パッケージ、Dockerイメージを残します。異なる内容のファイルは手動で確認してください。

ビルドと実行を分ける場合は `make demo-build` の後に `bash scripts/quickstart.sh demo` を実行します。エンジンはrelease版を使用します。開発用セッションが有効なため、ローカルのループバック限定で使用してください。強制終了やDocker停止で後片付けに失敗した場合は、ログに出たランダムなプロジェクト名と `docker compose ls -a` を照合し、そのデモだけを確認してください。

## Python と Jupyter で集計する

上記と同じ準備で、次のいずれかを単独で実行します。uv が Python 3.11 の環境へ[クライアント](../../clients/python/README.md)と SQLAlchemy 1.4 用の方言、分析ライブラリを導入します。Jupyter サーバーの起動は不要です。

|コマンド|入力|成功時の実行済み Notebook|
|---|---|---|
|`make demo-python`|合成売上 1,000 件|`target/demo-notebooks/sales.ipynb`|
|`make demo-python-tlc`|上記 TLC ファイルの先頭 10,000 件|`target/demo-notebooks/tlc.ipynb`|

[共通の分析ノート](analysis.ipynb)を専用カーネルで実行します。実行後は出力ファイルを VS Code や Jupyter で開き、カテゴリ別または支払方法別の件数、欠損件数、合計・平均金額（セント）を確認できます。TLC はファイル内の標本です。月全体の推計には使えません。

- `PASS detail`、`PASS category`、`PASS boundary` は各 SQL の値、列型、NULL 位置が DuckDB と一致したことを示します。[検査コード](../../scripts/quickstart_analysis.py)では列名の大文字小文字を揃え、Arrow の列型と SQLAlchemy の DB-API 型・Python 値を別々に検査します。
- `PASS frames` は Pandas と Polars で明細から計算した集計値・Arrow 論理型・NULL 位置の一致です。ページ取得後は全明細をメモリに保持する小規模な例です。
- 接続先はコマンド終了時に破棄されます。分析を変更するときは共通ノートを編集し、同じ make コマンドで再実行します。出力は成功時に置換され、失敗時には前回分が残るため終了コードを確認してください。`make demo-clean` 後も出力は残ります。

[段階4-02 のローカル照合結果](../../docs/measurements/stage-4-02.md)

## dbt で明細と集計を構築する

リポジトリのルートで各コマンドを単独で実行します。事前のデモ実行や dbt のグローバルインストールは不要です。TLC 版は上記の公開データ取得条件を確認してください。

|コマンド|入力|ブラウザーで開く品質・リネージュレポート|
|---|---|---|
|`make demo-dbt`|合成売上 1,000 件|`target/demo-dbt/sales.html`|
|`make demo-dbt-tlc`|NYC TLC Yellow Taxi 2019年1月の先頭 10,000 件|`target/demo-dbt/tlc.html`|
|`make demo-dbt-1m-tlc`|100万件|`target/demo-dbt/tlc-1000000.html`|
|`make demo-dbt-10m-tlc`|1,000万件|`target/demo-dbt/tlc-10000000.html`|

1. 専用の [dbt アダプター](../../clients/dbt-adapter/README.md)で CSV の seed、ビュー、実表への変換と日本語の値を検査します。[dbt プロジェクト](dbt/)で `sales → fact → by_category` を構築します。集計列は区分、件数、金額あり件数、セント合計です。
2. コピーした入力に対し、ID 1 の区分・金額訂正、ID 2 の金額欠損、ID 3 の取消、遅着 1 件の追加を模擬します。追加区分は検査専用です。原本ファイルは変更しません。
3. Stream から変更 ID と変更前後の区分を保存し、該当明細と影響区分を MERGE します。同じ差分を再適用し、続いて一時環境の両モデル表を削除して全再構築します。最後に追加区分の全明細を取り消し、集計行の削除も確認します。
4. 各段階の dbt test で明細キー、件数・金額の整合、明細と集計の件数・金額あり件数・合計金額を照合します。全行全列をキー順に DuckDB と照合し、再適用・再構築の結果を増分結果とも比較します。差異があればコマンドは失敗します。
5. `PASS dbt lineage and quality` と終了コード 0 を確認します。HTML は最新の成功時のみ置換され、失敗時や `make demo-clean` 後も残ります。列の由来は dbt の依存情報とコンパイル後 SQL から検証します。

通常の2デモでは明細確定後、下流に渡すキーを意図的に省きます。途中に表示される `Missing change keys` はこの試験に限り想定内です。上流の成功と下流の失敗を検査し、保存済みのキーを読み直して新しい dbt プロセスで両モデルを再実行します。構築中に他の書込みがないことを前提にしています。

100万件・1,000万件版は中断を注入せず、各 dbt run の経過秒を `DBT_SECONDS` で出力します。TLC 2019年1月分に加え、1,000万件版では2月分も検証済みの固定ハッシュで照合し、一時ディレクトリで使用します。入力は PyIceberg で50万件ずつ投入します。明細は各時点で Iceberg を読み、同じ DuckDB 期待表との完全外部結合で欠落・余分な行・値・NULL を比較します。集計は SQL で取得します。

[段階4-03 のローカル照合結果](../../docs/measurements/stage-4-03.md)

## Superset ダッシュボード

リポジトリの Playwright を使用します。macOS では標準のインストール先にある Google Chrome または Chromium を検出します。Linux ARM64 では、ローカルに導入した信頼できる Chromium 系ブラウザの実行ファイルを `CHROME_PATH` に絶対パスで指定してください。Node とブラウザに必要な共有ライブラリは標準の検索先に導入してください。ブラウザの起動時には親シェルのライブラリパスを引き継ぎません。

Superset 6.1.0 と dbt の依存関係を分けるため、初回は専用の Python 環境を用意します。既存環境を使う場合は SUPERSET_PYTHON に Python 実行ファイルの絶対パスを設定してください。

```sh
uv venv --python 3.11 target/bi-venv
export SUPERSET_PYTHON="$PWD/target/bi-venv/bin/python"
uv pip install --python "$SUPERSET_PYTHON" 'apache-superset==6.1.0' 'SQLAlchemy==1.4.54' 'pyarrow==18.1.0'
uv pip install --python "$SUPERSET_PYTHON" --no-deps --no-build-isolation --offline clients/bi
make demo-bi
```

|コマンド|入力|終了後に開くファイル|
|---|---|---|
|`make demo-bi`|合成売上 1,000件|`target/demo-bi/sales.html`|
|`make demo-bi-tlc`|NYC TLC Yellow Taxi 10,000件|`target/demo-bi/tlc.html`|
|`make demo-bi-10m-tlc`|同 1,000万件|`target/demo-bi/tlc-10m.html`|

TLC は上記の dbt デモと同じ公開データを取得します。各コマンドは順に実行します。実行中は専用の Superset に原表と集計表のチャートを保存し、2つのログインと Python から dbt 更新中の集計表を読み取ります。両ログインは同じ読取り専用 SQL ロールを使用します。確定後にデモ専用の SQL エンジンを強制停止し、再起動後に同じセッションと Chrome で検証します。終了時にサーバーと一時データを削除します。HTML は画面の記録と実測値を収めたオフラインレポートです。再実行に失敗した場合、前回成功時のレポートはそのまま残ります。

### 5-01　公開世代と障害復旧（開発版）

上記の Superset 専用環境を準備し、`SUPERSET_PYTHON` を指定して `make demo-recovery` を実行します。実データを取得する場合は `make demo-recovery-10m-tlc` を選択します。各コマンドは専用の一時環境で dbt、Edge、SQL エンジンを強制停止し、再起動した環境へ再接続して未完了バッチを再開します。最後に環境を撤去します。結果は端末の PASS と終了コードで確認してください。

**既存の専用環境に再接続する場合**は、同じバージョンの dbt・専用アダプター・Python クライアント・DuckDB がある環境で、リポジトリ直下から実行します。実行中のローカル Edge のポートを `LH_PORT`、同じ利用者の有効なトークンを `DBT_ENV_SECRET_LH_TOKEN` に環境変数で渡します。

```sh
python -B scripts/mart_resume.py --port "$LH_PORT"
```

このコマンドは書込みを行います。WH と GD.S の専用マート、mart_stream、mart_inbox、mart_done、mart_ops と初期公開済みの PUB_FACT_0・PUB_SUMMARY_0 が必要です。空の環境や旧プレビュー用の移行処理は含みません。専用の書込み元を1つに限定し、処理が完了するまで原表更新を止めてください。別の処理がまだ実行中なら並行起動しないでください。

未完了があればそのキーで dbt を再開します。未完了がなければ新しい Stream 差分を取り込み、差分が空なら現行世代を検査します。両モデルをまとめて読むときは、キャッシュを無効にした接続で [pin](../../scripts/mart_reader.py) を1回呼び、返された2つの表名を最後まで使ってください。直接 fact と by_category を読む場合、別々の世代が見える可能性があります。世代の自動削除や第三者による変更の禁止は実装していません。[検証範囲](../../docs/measurements/stage-5-01.md)
