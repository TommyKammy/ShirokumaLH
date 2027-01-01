# ローカルソースプレビュー

個人開発の実験用です。最初は合成データだけを使ってください。SQL、Python、dbt、Superset、NUMBER38、公開世代を同一ホストで順番に検証します。各デモは個別の一時環境で完結します。Cloudflare の準備は不要です。

## 対象と実行方法

確認対象は Apple Silicon の macOS と Ubuntu x86_64。Rust 1.97.1、Node.js 26.13.0、pnpm 12.23.0、uv 0.9.28。Python 3.11.14 は uv で用意します。Cargo.lock と pnpm-lock.yaml は固定し、Rust は事前に rustup で該当版と wasm32-unknown-unknown を用意してください。Git、make、Bash、curl、OpenSSL、ローカルの Docker Compose、Google Chrome（Linux は環境変数 `CHROME_PATH` に実行ファイルの絶対パスを設定） も使用します。検証時の Docker Engine は 28.4.0、Compose は 5.1.1、Chrome は 159.0.8154.113 です。ブラウザー、Docker、OS の版は記録のみです。

ソースアーカイブの場合は同じ場所にチェックサムを置き、展開後にルートで実行します。以下の NAME を実際のファイル名に合わせてください。チェックサムは破損の検出に使用します。

```sh
NAME=ShirokumaLH-xxxxxxxxxxxx
shasum -a 256 -c "$NAME.sha256"
tar xzf "$NAME.tar.gz"
cd "$NAME"
make preview-check
```

Git から直接試す場合は対象コミットで最後のコマンドだけを実行します。初回はパッケージとイメージの取得、Rust のビルドに時間がかかります。Docker に展開先の読取りを許可してください。

|工程|成功時の確認先|
|---|---|
|SQL|端末の PASS preview demo-test。履歴、複製、差分、再送を含む|
|Python|target/demo-notebooks/sales.ipynb|
|dbt|target/demo-dbt/sales.html|
|Superset|target/demo-bi/sales.html|
|NUMBER38|38桁の加算・乗算、NULL、39桁の拒否と設定解除|
|公開世代|50万件の3モデルを参照し、更新と再送の前後を照合|

成功時は6つの PASS preview が並びます。レポートは最後に成功した版が残るので、当該実行の終了コードも確認します。データとサーバーは各工程で破棄し、ソースとビルド成果物は残します。TLC 公開データはこの経路では取得しません。[任意の個別デモ](README.md)で利用できます。

## 配布対象

開発者はコミット後に Git ルートで `make preview-pack` を実行します。target/preview に HEAD の短縮 SHA を付けた tar.gz、ファイル一覧、SHA-256 を作ります。未コミットの変更は含みません。Git のない展開先では再梱包しません。

- Apache-2.0 の LICENSE、README、ソース、テスト、ビルド定義、デモ、設計資料を含みます。他構成の参照用ソースも含みますが、評価対象はローカル Native に限定します。
- CI 設定、過去の計測用 PNG、実行環境、生成レポート、TLC 原本、コンテナイメージは含めません。過去の計測資料の画像は Git リポジトリで参照してください。既存の3D配布物とは別の開発用アーカイブです。
- [固定ファイル](locks/)は Python 3.11.14 を使います。Linux の Notebook では追加の `notebook-linux.txt` も照合します。各 .in から `uv pip compile --python 3.11.14 --no-header --no-annotate -o sql.txt sql.in` と同様に用途ごとに生成します。外部ランタイム依存は版を固定し、ローカルのアダプターは同じツリーから構築します。Python のビルド用依存や各 wheel のハッシュは固定していません。コンテナは Compose の上書きで4イメージのダイジェストを指定します。

## 追加2工程の見方

ルートで `make demo-numeric` と `make demo-generation` を個別に実行できます。固定依存を使用するには各コマンドの前に `QUICKSTART_LOCKED=1` を付けます。外部のサービスやセッションを指定する必要はありません。

- 数値では `ALTER SESSION SET INTEGER_MODE = 'NUMBER38'` を指定し、BIGINTの38桁の値に文字列の '2' を加算します。桁あふれはNUMERIC_VALUE_OUT_OF_RANGEです。解除後は64ビットに戻ります。
- 公開者が売上を25セント訂正して同じ要求を再送します。読取り側で `USE GENERATION LATEST` に固定した世代0は248875759セントのままです。`USE GENERATION 1` で248875784セントになります。明細・カテゴリ集計・総額の件数と金額をそれぞれ確認し、`RESET PUBLICATION SESSION` で解除します。

## 既知の制限

- [互換仕様](../../docs/spec/snowflake-compat.md)は機能単位です。Snowflake 実機との一致、任意の dbt プロジェクトや全 BI 方言への対応は未確認です。
- 専用の単一書込み元を前提にします。dbt の明細と集計表には公開時点の差があります。復旧試験はローカルの特定の中断点です。全障害での一回限りの実行を保証しません。
- 1,000万件では SQL エンジンだけで約2.1 GiB のピーク RSS を観測しました。ホスト全体の必要容量は別です。キャッシュやクエリ形状で時間は変動します。
- Linux ARM64 のソースビルド、Windows、Intel Mac の全工程、実運用の可用性や性能は未判定です。00a 正式採取は保留、3E と Cloudflare 本番検証・課金は凍結中です。
