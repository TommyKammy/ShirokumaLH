# 手元で試す ShirokumaLH

Docker上にPostgreSQL、Lakekeeper、SeaweedFSを起動し、ホスト上のRustエンジンとNode Edgeを通じてIcebergを操作します。デモは一回完結型で、終了時に専用Composeプロジェクトとデータを削除します。Cloudflare、Snowflake、外部アカウントの設定は不要です。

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
