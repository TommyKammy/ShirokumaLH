# 3M-04　2親の更新、Icebergの公開とStreamの読取り

基準 4a9be51。単一Nativeの開発試験。00a正式採取は保留し、段階3Eは凍結。

## Dynamic Tables

[Node実装](../../apps/edge/src/node/dynamic.ts) は次の限定構文を受け付ける。両親の定義と試験手順は [chain](../../scripts/stage3m_chain.py) を参照。

```sql
CREATE DYNAMIC TABLE GD.S.MART_SALES TARGET_LAG='1 MINUTE' WAREHOUSE=WH AS
SELECT a.category, COUNT(*) AS lines, SUM(a.net-b.net) AS net
FROM GD.S.GROSS a JOIN GD.S.RETURNS_DT b ON a.category=b.category
GROUP BY a.category
```

- 完全修飾名、別名A・B、同名キーの内部等結合、COUNT(*) と SUM(A列±B列)。NULLキーは結合しない。各親のキーが一意でない場合は結合後の行を数える。
- SHOW DYNAMIC TABLES の SOURCE_TABLE は複数入力をカンマで区切り、COLUMN_LINEAGE は両側のキーと金額列を記録。登録済み祖先のTask ID・期間と依存循環を作成時に確認する。
- 1親は既存の AFTER、2親は同一TARGET_LAGの定期Task。子の左右のStreamから変更キーを重複排除して再集計し、削除も含め1回のMERGEで処理する。祖先に未消費変更があれば初回作成を拒否し、更新開始判定時にはスキップする。生成Taskの内部列名 LH_PARENT_PENDING はこの判定に使用する。
- 独立レビューの片親未消費中の公開と試験漏れ、再レビューの初回CTAS漏れを修正。返品側を停止し売上側だけ更新した期間に、子の旧値維持・SKIPPED・新規作成拒否を確認。子を停止して両親を確定しEdgeとSQLエンジンを強制終了。再起動後に子を再開し、削除と再挿入、左右の未消費件数ゼロを確認した。
- 親子は段階的に公開する。判定後の新規書込みや別々に到着する業務イベントを同じ世代に固定する保証はない。厳密な同時公開は以下の別経路。

## 4表同時公開と直接読取り

[可視性試験](../../scripts/stage3m_visible.py) は、カタログへの確定前と確定直後の応答喪失を別々に注入した。クライアント・エンジン・Edge停止中にPyIcebergから直接読取り、識別列を使って4表を照合した。

|時点|売上|返金|在庫|進捗|
|---|---:|---:|---:|---:|
|確定前に停止|1000|0|5|0|
|確定後に停止|990|10|6|1|
|同じ操作IDで再送し第9版まで更新|910|90|14|9|

停止中に固定したmetadata_locationは第9版の後も元の4表を返した。SQL側の同時JOINでは整合した版のみを観測した。更新をまたぐ外部クライアントの独立した4回の最新読取りには同一時点保証がない。

## Stream復元

[100万行の試験](../../scripts/stage3m_span.py) で列を削除してからID 900000の金額を変更。管理下の単一ファイル・連続UPDATEの位置情報を使い、変更前後とも8行グループ中1つ、変更前は4列中3列を読んだ。削除・挿入の金額と行ID、行グループ境界の2行更新も照合した。

列削除時に旧スキーマとの不一致で全走査した経路と、現行列のフィールドIDと型を照合する修正後を同じデータで測定。Parquet GET応答は92,715,347→2,691,177バイト、経過時間は731→70ms、エンジンRSS増加は92.1→0.9MiB。各1回の参考値。新規の管理対象ファイルは1グループ最大131,072行。既存ファイルの再配置は行わない。変更位置を確定できない分散更新では通常の差分復元を維持する。

## 1億件の分散更新とBI同時参照

[実行コード](../../scripts/stage3m_live.py)。100万行ずつ100回投入した売上表の4区間（先頭ID 500000、25500000、50500000、75500000）を各100行更新し、返金額も訂正。単一ホストで4本のUPDATEを順次実行。集計は2カテゴリ。自動実行と区別するため長いlagを指定し、親2表と子1表を順に手動REFRESH。Supersetの2利用者は同一チャートをキャッシュ無効で同時参照した。

|更新開始からの経過|秒|
|---|---:|
|売上400行と返金1行の更新|4.005|
|売上親の反映確認|9.933|
|返金親の反映確認|10.035|
|子の反映確認|10.175|

2利用者各65回、最大応答157.5msと157.1ms。子の旧値・新値のみ観測し逆戻りなし。売上原表も再集計して一致した。1億件は更新時の親判定修正を含む。実行中に追加した初回CTASの事前判定は、別途200万件で2利用者各24回と片親停止試験を実施。今回の結果は全モデルの同時確定や複数ノードでの分散実行を示すものではない。

SQL互換性はローカル期待値502式に一致。単一Native・限定構文の3M-04は完了とし、3M-05へ進む。次の課題は世代単位の公開、複数ファイルの変更位置記録、任意の依存グラフへの拡張。
## 回帰と再現

Edgeの型検査とTask・Dynamic Tables 11件、Rust Task 3件、Stream単体6件・実カタログ8件、Parquet符号化3件が合格。計時専用の符号化試験1件は既定のignore。従来の1親連鎖更新と権限外の同名Taskを対象にしない回帰も合格。独立再レビューで片親停止中の初回作成を含む指摘の解消を確認した。

リリース版SQLサーバーとローカルNode用WASM・バンドルをビルドして実行する。spanはdbt環境、visibleはPyIceberg・DuckDB環境、distributedはLH_BI_PYTHONにSuperset用Pythonを指定する。開発用の短縮タイマーを使用。

```sh
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 LH_STORE_TMPFS=1 LH_STORE_TMPFS_GIB=6 LH_LOW_RSS=1 SHIROKUMA_TARGET_PARTITIONS=4
bash scripts/stage3f-native.sh --isolated --3m-chain
bash scripts/stage3f-native.sh --isolated --3m-span
bash scripts/stage3f-native.sh --isolated --3m-visible before
bash scripts/stage3f-native.sh --isolated --3m-visible after
LH_FLOW_ROWS=100000000 bash scripts/stage3f-native.sh --isolated --3m-distributed
```
