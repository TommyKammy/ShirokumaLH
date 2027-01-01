# 6-06　SQL互換性と導入経路

基準は a60685f。単一Nativeの個人開発用。Snowflake実機との比較は行っていない。判定はローカルの固定期待値と変更前後の差分による。試験数から互換率は推定しない。

## SQLとクライアント

|対象|結果と境界|
|---|---|
|第1〜22次|518式。変更前後の保存結果を比較。UUID_STRING、GETDATE、SYSDATE の値だけが異なり、これらの型は同じ|
|第23次|32式。第20〜22次の再実行は重複加算しない|
|第24次|90式。5-02初回の62式に追補28式がある。したがって旧612式を含む既存640式|
|[第25次](../../scripts/stage6_sql.py)|21式。HAVERSINE 17式と米国東部の春秋の時刻変換4式。別途VIEW・CTASで値とNULL許容列をDB-API、Arrowで確認|
|[生成SQL](../../scripts/stage4_generated.py)|dbt 4モデル、SQLAlchemy 3マート、Superset 15件。アダプターが出力したSQLを使用|

[Snowflakeの距離関数](https://docs.snowflake.com/en/sql-reference/functions/haversine)の例でニューヨークからロサンゼルスまで約3936.385096389 km。旧版は関数不明、新版は緯度・経度の順で4つの数値を取り、半径6371 kmの球面距離をDOUBLEで返す。NULL入力はNULL。日付変更線、対蹠点、極、負の経度、逆方向を確認。入力は有効な度数を想定し、地理型、座標範囲外、文字列強制変換は対象外。

UTCからニューヨークへの春の欠落と秋の重複を確認した。逆方向の曖昧な現地時刻、全地域の規則、NOT NULL制約の伝播、列を丸め桁に使うモード付きROUNDは引き続き制限がある。第24次には非対応をエラーとして確認する試験も含む。

## 公開データの照合

H. Fanaee-T (2013), [Bike Sharing](https://doi.org/10.24432/C5W894), UCI Machine Learning Repository。[配布条件](https://archive.ics.uci.edu/dataset/275/bike+sharing+dataset)は[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)。hour.csvのID、日付、時、勤務日、一般・登録・合計利用数を抽出し、列名と型を変換した。原本は同梱しない。

[検査スクリプト](../../scripts/stage6_bike.py)はZIPのSHA-256を照合し、Nativeに500行ずつ投入。DuckDBは元CSVを別に解析する。ID順17,379行×7列、勤務日区分と時間帯別48組、月別24組が一致。一般と登録の合計が総数と異なる行は0件。全17列の検査や大規模な性能試験は対象外。

## 再現

リポジトリ直下でDockerを起動し、Macでソースビルドを含む4工程を実行する。Linux ARM64の検証は同じソースから cargo zigbuild で作成した aarch64-unknown-linux-gnu のreleaseサーバー、Macで生成したWASM、LinuxでビルドしたNode Edgeを配置し、同じスクリプトに --runtime-only を渡した。このオプションはソースビルドや由来を検証しない。両OSとも依存キャッシュを利用し、各デモに専用のDockerプロジェクトを作る。

```bash
bash scripts/preview-check.sh
work=$(mktemp -d)
curl -fLsS 'https://archive.ics.uci.edu/static/public/275/bike+sharing+dataset.zip' -o "$work/bike.zip"
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 QUICKSTART_LOCKED=1
native_trial() {
  uv run --no-project --isolated --python 3.11.14 \
    --with-requirements samples/quickstart/locks/dbt.txt \
    --with ./clients/python --with-editable ./clients/dbt-adapter \
    --with ./clients/bi --with SQLAlchemy==1.4.54 \
    bash scripts/stage3f-native.sh --isolated "$@"
}
native_trial --compat78 "$work/compat.json"
native_trial --4-sql gap
native_trial --5-sql
native_trial --6-sql "$work/bike.zip"
uv venv --python 3.11.14 "$work/bi"
export LH_BI_PYTHON="$work/bi/bin/python"
uv pip sync --python "$LH_BI_PYTHON" samples/quickstart/locks/superset.txt
uv pip install --python "$LH_BI_PYTHON" --no-deps --no-build-isolation clients/bi
native_trial --4-generated
```

### Linuxで再現する場合

Ubuntu ARM64のColima VMで確認。ホストで次の2コマンドを実行した。ソースと生成物を同じ版で揃え、Linux側でNode 26.13.0、pnpm 12.23.0、uv 0.9.28、Docker Compose、ps、Chromiumとその実行依存を用意する。

```bash
cargo zigbuild --locked --release --target aarch64-unknown-linux-gnu -p shirokuma-server
bash apps/edge/scripts/build-core.sh
```

Linux側でサーバーを target/release/shirokuma-server、WASMを apps/edge/wasm/core.wasm に配置し、以下を実行する。CHROME_PATHは事前にローカルのブラウザ実行ファイルの絶対パスに設定する。

```bash
export CHROME_PATH="${CHROME_PATH:?Set the local Chromium executable}"
pnpm install --frozen-lockfile
pnpm --dir apps/edge build:node
bash scripts/preview-check.sh --runtime-only
```

今回のVMにはlibatomicとブラウザ実行依存が不足していた。専用ディレクトリに展開し、Nodeの起動用スクリプトでそのライブラリ検索先とフォントを指定した。ブラウザはPlaywrightのChromium headless shell。素のLinuxで依存導入まで自動化できたという判定はしない。

- NotebookはLinuxでのみ追加されたgreenletを別ファイルに固定し、余分な依存を検出する照合を維持した。
- Node 26のスレッド名がnode-mainthreadになりRSS監視が失敗した。Linuxでは各PIDの実行ファイル本体を参照する。
- BIの子プロセスでブラウザ指定が失われていた。Quickstartは試験用環境変数の一括解除後、明示されたCHROME_PATHだけをブラウザ選択に使う。相対パスは拒否する。

## 回帰・独立レビュー

- エンジン272件、SQL 24件合格。速度試験1件は既定除外。macOS releaseのリンク時には大きな __eh_frame に関する警告が残る。BI単体6件、Workbenchの型検査、102件、ビルド、実Chromeの履歴・統計・結果比較を再実行し合格した。
- Antigravity（Gemini 4 Neon xHigh）の静的レビュー初回はREQUEST_CHANGES。OSと起動モードの対応、欠落した実行ファイルの診断、距離関数の引数・非軸上の対蹠点、関数登録順の4件を修正。再レビューはAPPROVE。Macのランタイム専用指定とLinuxの引数なしは終了2、Linuxで実行ファイルがない場合は対象名を出して終了1を確認した。
- 再レビュー依頼後のQuickstart側のCHROME_PATH引継ぎは独立判定外。Codexが引継ぎ前の失敗、引継ぎ後のChromium実行と相対パス拒否を確認した。ブラウザの未指定時には空文字を候補から除外する。Linuxは実行ファイル名がnodeの構成に限った。

## 総合判定

最終実装 cb63be1 の内容で、関数順変更後にビルドし直したサーバーとWASMを使用。既存640式と追加21式、生成SQL、UCI照合を再実行し合格した。Quickstartは合成売上1,000行で以下の結果となった。

|環境|SQL・再送|Python|dbt|Superset・再起動・実ブラウザ|
|---|---|---|---|---|
|macOS arm64 ソースからビルド|合格|合格|合格|合格、表示836 ms|
|Ubuntu aarch64 実行環境|合格|合格|合格|合格、表示917 ms|

両方とも4工程通しで終了0。表示時間は同じホストで並行した単発値で、OS間の速度比較には使えない。Linux x86_64のネイティブビルド、Linuxでの配布ソースからの導入、配布アーカイブの再試験は未実施。

**6-06は上記2構成で合格。段階6全体は継続、preview.3は公開保留。** 6-01、03、04、05は単一Nativeの各測定範囲で完了。6-02は修正後の画面回帰が通ったが独立承認は未取得。6-06の独立承認を6-02には適用しない。

次の6-07で6-02の通知と空枠の修正を独立確認する。計画のLinux x86_64を実機またはCIで検証し、対応範囲を明記する。配布候補のコミットとアーカイブのSHA-256を固定し、対象OSでアーカイブ展開から4工程を再確認する。成功した構成と既知制限を記載した段階で公開を再判定する。段階7の優先順位は[残存Gap](stage-3f-gap-refresh.md)を参照。

00a正式採取は保留。段階3EとCloudflare本番検証・課金は凍結を継続する。
