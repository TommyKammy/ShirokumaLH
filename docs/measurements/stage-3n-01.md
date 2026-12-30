# 3N-01　NYC Yellow Taxi のローカル検証

## 利用範囲

出典は [NYC Taxi and Limousine Commission の配布ページ](https://www.nyc.gov/site/tlc/about/tlc-trip-record-data.page)。事業者由来でTLCが正確性を保証しないため、データの正しさとエンジン間の再現性を区別する。[NYC.gov 利用条件](https://www.nyc.gov/main/terms-of-use) の知的財産・免責条項を確認した。今回の範囲は公開Parquetのローカル取得・分析。原本や個別行の再配布許諾は確認しておらず、配布物には取得コード、ハッシュ、測定結果だけを含める。市による推奨を意味しない。

2019年1月〜2020年3月の15ファイル、100,310,506行から配布月順・物理行順で先頭100万、1,000万、1億行を使用。時刻で選別せず、重複、負数、欠損を保った。原本19列のうち airport_fee は全件NULLのためDOUBLEに格納。時刻はマイクロ秒のNTZ、金額は元のDOUBLEを維持。支払別集計だけは行ごとに100倍・四捨五入して整数セントを合計した。

## 再現手順

単一Nativeの隔離スタックを使用。00a正式採取は承認待ち、段階3EとCloudflare本番検証・課金は凍結。Python 3.11で次の環境を指定する。

- PATHのpython3は既存のdbt検証環境（dbt-core 1.12.8、dbt-duckdb 1.12.0）。
- LH_EXTERNAL_PYTHON はPyIceberg 0.12.0、PyArrow 27.0.0、DuckDB 1.4.3。DuckDBのiceberg、httpfs拡張を事前に用意。
- LH_BI_PYTHON はSuperset 6.1.0、PyArrow 18.1.0と clients/bi のローカルパッケージ。

```sh
cargo build --release -p shirokuma-server
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 LH_STORE_TMPFS=1 LH_STORE_TMPFS_GIB=6 LH_LOW_RSS=1 SHIROKUMA_TARGET_PARTITIONS=4
export LH_TLC_DIR="$(mktemp -d)"
"$LH_EXTERNAL_PYTHON" -B scripts/stage3n_source.py "$LH_TLC_DIR"
for rows in 1000000 10000000 100000000; do
  LH_TLC_ROWS=$rows bash scripts/stage3f-native.sh --isolated --3n-tlc || exit 1
done
```

## 照合と計測方法

[試験コード](../../scripts/stage3n_tlc.py) はShirokumaLHで空表を作り、PyIcebergで最大100万行ずつ追記。行位置RIDと隔離表専用の内部行IDを付与する。外部ライターによる試験専用ロードであり、通常のSQL書込み性能や変更履歴の検証には使わない。

- DuckDBの原本読取りを基準に、Icebergの現行マニフェスト上のParquetと、ShirokumaLHのSQLから取得したArrowを別々に全行照合。RIDの連続性、全19列の値・NULLを検査。値比較の際は型を揃える。バイト列や返却型の完全一致は主張しない。
- 支払区分別件数・金額、日別件数・非NULL数、乗車地点別件数・負額件数、乗降ペア上位20件を原本と両エンジンで照合。SQL実行の後にdbtで支払別マートを作成。Pythonで全グループを照合し、Superset保存チャートのキャッシュを使わない応答で支払別合計を確認。
- 同じIcebergスナップショットを各4並列で読む。DuckDBは別のPythonプロセス内で実行し外部ファイルキャッシュを無効化。ShirokumaLHは結果キャッシュを無効化し、Python DB-APIからEdge経由で取得。経過時間には結果変換を含み、後者だけHTTP往復がある。実用経路の比較であり純粋なエンジン速度差ではない。
- 物理I/OはローカルオブジェクトストアのGET応答バイト。ディスクI/Oや書込み量とは異なる。RSSは約20ms間隔でSQLエンジン単体（Edge・クライアント除外）とDuckDBを含むPythonプロセスを標本測定。短いピークは見逃し得る。各規模1回、SQLごとに2回連続実行し、コールド起動は保証しない。

## 分析結果

[48回の測定値](stage-3n-01.csv)。各列の時間は4本の初回または2回目を合算。GET件数・応答量は初回4本のデータとメタデータの合計。RSSは8回の測定中の最大値。入力のチェックサム確認を含むPyIceberg追記の経過時間は順に0.59秒、4.82秒、48.82秒。

|件数|経路|初回 秒|再実行 秒|GET件数|応答 MB|最大RSS MiB|
|---:|---|---:|---:|---:|---:|---:|
|100万|ShirokumaLH|0.1855|0.1564|20|9.44|66.8|
|100万|DuckDB|0.1910|0.1603|24|9.51|164.2|
|1,000万|ShirokumaLH|0.6204|0.5918|180|92.36|136.0|
|1,000万|DuckDB|0.5685|0.5390|184|92.95|234.6|
|1億|ShirokumaLH|3.9128|3.7660|1,717|935.90|157.4|
|1億|DuckDB|4.8063|4.6216|1,720|942.12|390.9|

1,000万件ではDuckDB、1億件ではShirokumaLHの初回合計が短い。1億件の日別集計はShirokumaLHで1.5211秒、データGET約400 MBで4本中最大。読取り量は両者で近く、回数も行数にほぼ比例している。次の比較では日付範囲の絞り込み、変更ファイルの分散度、履歴の長さを独立に変える。固定順の単発測定から一般的な優劣は判定しない。

## 判定

3N-01は単一Nativeの読取り検証として完了。3規模とも物理ファイルとSQL経由の全19列、4分析、dbtの件数と支払合計、Supersetのグループ別合計に不一致なし。SQL全列照合は順に1.16秒・10.57秒・113.27秒。保存チャートは集計済みの4・5・6行に対するAPI応答で48.5・36.4・46.3 ms。原本をBIから直接集計する時間ではない。全列照合の時間には原本読取り・比較も含み、他の回帰試験と一部並行したため参考値。

原本先頭1億件をDuckDBで別途集計すると passenger_count 欠損558,658件、airport_fee 欠損1億件、total_amount 負値218,991件、降車が乗車より早い行1,112件、距離ゼロ898,187件。原因の推定や除外は行わなかった。

予行で判明したdbt新規接続のウェアハウス未選択を、明示設定時のみ各接続で選択するよう是正。DuckDBの事前実体化でGETが計測されない問題は別プロセスのビューとキャッシュ無効化で是正。独立レビューで指摘されたSQL経由の未照合と計測経路差の説明不足を修正し再確認した。照合異常系を含む14件、Python 100件、BI方言16件、既存の2ファイルStreamと100万行月次比較が合格。次は3N-02で疎な更新と複数世代の復元を検証する。
