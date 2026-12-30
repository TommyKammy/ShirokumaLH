# 段階3I-04　外部読取りと第十四次 SQL Gap

2026-12-30。個人開発用のローカルNative、Lakekeeper、SeaweedFSを使用。外部クライアントは読取りだけを行い、DDL・データ作成・再編成はShirokumaLHのSQLから実行した。00a正式採取・段階3E・本番検証は対象外。

## 外部読取りの契約

[試験コード](../../scripts/stage3i_external.py) はRESTカタログで専用DBに新設した物理表を特定し、現在のメタデータJSONの場所を固定する。外部クライアントへ論理表名を公開する仕組みや、外部アクセスへのSQLマスキング適用は検証していない。

| 経路 | 参照方法 |
|---|---|
| PyIceberg 0.12.0 | StaticTableを固定し、scanでIceberg列を選択。集計はPyArrow |
| DuckDB 1.4.3 | iceberg拡張のiceberg_scanに同じメタデータJSONを渡し、SQLで集計 |
| PyArrow 27.0.0 | PyIcebergのマニフェスト計画で現行ファイルを取得しParquetFileで直接読取り。最上位列はParquetのfield_idで投影し、不在列は型付きNULL。削除ファイルを伴う場合は拒否 |

PyArrow経路はマニフェスト計画をPyIcebergと共有する。物理フォルダー全件を読むと旧版が混入する。未対応の削除ファイル、入れ子のスキーマ変更、DEFAULT補完にはこの試験用実装を流用しない。

小表ではNUMBER(38,2)の上限・負数、DATEの閏日、TIME、TIMESTAMP_NTZのマイクロ秒、LTZ、TZ、NULL、日本語と絵文字を確認。TZは外部でUTC時刻とオフセット分の構造体として現れる。+05:45と−03:30の瞬間・オフセットを別々に比較した。外部で復元する場合はUTC値を指定オフセットへ変換する必要がある。

改名した列はIDを維持し、旧名再利用と削除後の異型再作成は新しいIDとなる。DDL前、変更後の新旧ファイル混在時、COMPACT後の値を比較し、保存した過去2版を再読した。過去版の照合は当時の定義を使用する。現行列で投影するSQLのTime Travelや、GC後の読取り保証とは区別する。

## 計測条件

24か月×5分類の売上マート。Native SQLの返却を20万行単位で取得し、IDの連続性を確認。外部3経路でID順に整列し、ID、売上月、商品分類、数量、金額の5列をArrowで全件比較する。再編成後にNativeからも再取得して照合する。内部行IDは含まない。

集計は月・分類別の件数と金額合計。各経路でIDの下限を0、−1、−2、−3と変えて全行を対象とし、120組を毎回照合。初回を除く3回の中央値を使用する。Nativeは開発ビルドとローカルEdge・DB-APIを経由する。DuckDBはプロセス内で実行し、Arrowの2経路は対象の4列を読み込んでから絞り込む。外部の接続とメタデータ位置の特定は計測外。全列照合後のウォーム測定であり、実行方式、キャッシュ、並列度が異なる。各製品の一般的な速度比には換算できない。

## 最終測定と判定

48ec2b4で個人開発向け3I-04を完了。1,000万行を128ファイルから14ファイルへ再編成し、Nativeの前後と外部3経路の各時点で全5列の差分はゼロ。全経路で120組の件数と金額が一致した。

| 読取り・集計経路 | 128ファイル ms | 14ファイル ms | 時間短縮 |
|---|---:|---:|---:|
| Native SQL | 1,456.9 | 914.8 | 37.2% |
| DuckDB | 26.9 | 26.7 | 0.7% |
| PyIceberg + Arrow | 1,041.3 | 453.8 | 56.4% |
| PyArrow | 1,415.1 | 485.2 | 65.7% |

DuckDBの0.2 ms差は各回のばらつきの範囲にある。Nativeは再編成後も最も遅い。最適化の判断にはリリースビルドでカタログ解決、ファイル読取り、集計、結果返却を分けて測る必要がある。

## 第十四次 SQL Gap

[19式とCTAS・ビュー試験](../../scripts/stage3f_compat.py) で文字数・UTF-8バイト数・ビット数・Unicodeコードポイントを区別。修正前は12式一致。未登録のCHARを追加し、CHRとともにスケール0のNUMBER引数を検査付きで処理する。BIGINTは列ごとそのまま渡す。修正後は19式一致、既存270式と合わせて289式がローカル期待値と一致した。Snowflake実機との比較は未実施。

## 回帰試験と独立レビュー

SQL 203件、エンジン248件（1件ignore）、数値26件、Python・dbt型契約、CHARのCTASとCHRのビュー経由の照合が合格した。範囲外・サロゲート・BIGINTを超える整数はRustの回帰試験で拒否を確認した。

静的レビューの指摘4件を採用し、再レビューで対応を確認した。

- 再編成後にもNative SQLから全5列を取り直し、再編成前と比較する。
- Arrowの2経路にもID列を含め、SQLと同じ条件で絞り込む。
- CHRの既存BIGINT入力は配列のまま渡し、不要な行単位の型変換を避ける。
- 少数ファイルの場合は、スナップショットが変わり内容が一致することを条件とする。200万行・2ファイルの追加試験では3ファイルに増えたが、全経路の値と集計は一致した。

## 再現

NativeサーバーとEdge（core.wasm含む）をビルドしDockerを起動する。CPython 3.11の専用環境で次を実行する。DuckDBの拡張は事前にインストールする。

```sh
python -m pip install 'pyiceberg[pyarrow]==0.12.0' pyarrow==27.0.0 duckdb==1.4.3 pytz
python -c 'import duckdb; duckdb.sql("INSTALL httpfs; INSTALL iceberg; LOAD iceberg")'
LH_FLOW_ROWS=2000000 LH_PARTS=2 bash scripts/stage3f-native.sh --isolated --3i-external
LH_FLOW_ROWS=10000000 LH_PARTS=128 bash scripts/stage3f-native.sh --isolated --3i-external
bash scripts/stage3f-native.sh --isolated --compat78 "$(mktemp -d)/gap.json"
```
