# 3M-01　Native クライアントの型とバッチ取得

基準 d9785fd、是正後 58e5f52。個人開発のローカル範囲で完了。00a正式採取は保留、段階3Eは凍結。

## 型と互換性

- Python 行、Pandas 3.1.2、Polars 2.2.0 で NUMBER(38,0) 最大値・負数・NULL・日本語・同一瞬間の +05:45 と -03:30 をページ越しに照合。PyArrow 27。Polars の固定時差は単体試験。途中終了後に同じ接続で SELECT 成功。
- BI の精度・スケール・NULL 許容情報を補正。SQLAlchemy の反映列の info["shirokumalh_type"] に元の論理型を保持。方言テストで確認。Superset 生成 SQL の検証は 3M-02。
- 第二十次は TRY_TO_NUMBER、TRY_TO_DECIMAL、TRY_TO_NUMERIC 各7式。別名の未解決を修正し14/21から21/21へ。既存分を含め478/478がローカル期待値と一致。Snowflake実機との比較は未実施。書式モデルと scale = precision は対象外。

## 整列した BIGINT 1列の全行照合

各条件は別のPythonプロセスで1回。結果キャッシュ無効、65,536行単位。SQL開始から初回取得、NumPy連番との全件照合終了までを計測。

| 行数 | 取得 | 初回 秒 | 全件 秒 | クライアント最大RSS MiB |
|---:|---|---:|---:|---:|
|100万|全件|0.163|0.165|100.6|
|100万|バッチ|0.142|0.208|95.7|
|1,000万|全件|1.805|1.813|172.6|
|1,000万|バッチ|1.406|2.025|98.9|

1,000万行で最大RSSは42.7%減。全件時間は約12%増。Edgeは先に全ページを生成する。サーバーRSS、幅広の表、DataFrame変換時の大規模性能は未評価。

## 再現とレビュー

Python環境に pyarrow、numpy、pandas、polars を導入し、ローカルのリリースビルドで実行。

```sh
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 LH_STORE_TMPFS=1 LH_STORE_TMPFS_GIB=6 LH_LOW_RSS=1 SHIROKUMA_TARGET_PARTITIONS=4
bash scripts/stage3f-native.sh --isolated --3m-clients
bash scripts/stage3f-native.sh --isolated --compat78 /tmp/compat3m.json
```

Python 98、BI 15、Rust engine compatibility 38、SQL 24件合格。独立静的レビューの3件（消費済みページの参照、UTC絶対値の確認、Decimal実型と桁情報の確認）を是正し、再レビューで解消を確認。
