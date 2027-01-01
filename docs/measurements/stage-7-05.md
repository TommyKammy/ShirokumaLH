# 7-05　複数モデルの公開と整数別名

## 公開と参照

[7-04の起動条件](stage-7-04.md)で専用台帳を使う。Pythonの `History(root, ("ORDERS", "BY_REGION", "CONTROL_TOTALS"))` でモデルを登録する。1～64個の引用不要な単純名（英字・下線始まり、英数字と下線、63文字以内、予約語を避ける）を大文字化する。構成と順序は台帳単位で固定。旧台帳はFACT・SUMMARYを維持する。既存の任意スキーマを自動追跡する機能ではない。

`publish_retry(request, payload, prepare, drop=drop)` で同じUUIDの物理表群を作り、検査後に台帳上でまとめて切り替える。prepareでは全書込みの完了を待つ。dropは冪等にする。指定時には公開処理の前後に未公開候補を検査し、作成者のファイルロックが解放された登録済み候補だけを回収する。失敗は記録し、次回再試行する。公開処理が止まっている間の回収には明示的にreapを呼ぶ。

```sql
USE GENERATION 1;
SELECT SUM(total) FROM BY_REGION;
SELECT amount FROM CONTROL_TOTALS;
UNSET GENERATION;
```

通常セッションのSELECTを対象にする。Node Edgeは毎分、30分以上未使用の固定を解除する。実行中は保護する。期限切れ後は再指定か解除を要する。プール返却前には解除する。dbtのrun-operationとSQLAlchemyは同一接続内で指定・解除する。Supersetは世代別に登録した明細・地域集計のチャートをprotected_chartsで保護する。任意のダッシュボードや別の接続への自動伝播は行わない。

## 再現と結果

隔離Native環境のstage3f-native.shで実行。--7-multi 100000000 はdbtとSQLAlchemy、LH_BI_PYTHONにSuperset環境を要する。100万件でも確認した。2公開者が世代0から同じ行を更新し、一方は全候補検査後にプロセスを終了。もう一方の+4の公開後に停止側の+2を同一要求で再送し、世代2で合計+6、残候補0、回収1件を確認した。Supersetの2クライアントで旧世代を並行参照し、更新後の各世代も検査。続いてdbtとSQLAlchemyで3世代を照合した。停止対象は公開者で、エンジンとEdgeの停止試験は7-04を参照。

--7-parallel 100000000 では設定ごとにプロセスを起動し直し、4分類の件数と金額合計を独立計算と比較した。RSSは約50ms間隔のSQLエンジン単体の観測最大値。

|目標並列度|初回 秒|後続3回の中央値 秒|RSS MiB|
|---:|---:|---:|---:|
|4|2.964|2.733|68.5|
|8|2.812|2.779|72.6|
|16|3.223|2.813|81.5|

初回は8、後続とメモリは4が最良。OSキャッシュは消去せず、測定順固定で他作業もあるため、小差を根拠に既定値は変更しない。

## 第29次

通常のNativeセッションで `ALTER SESSION SET INTEGER_MODE = 'NUMBER38'` を指定する。INT、INTEGER、BIGINT、SMALLINT、TINYINT、BYTEINTへの明示変換をSQL構文木でNUMBER(38,0)に変換する。SELECT、WITH、VIEW、CTAS向け。通常の列定義や暗黙変換は対象外。既定値への復帰は `ALTER SESSION SET INTEGER_MODE = 'LONG'` 。

各別名で正負38桁、64ビット超、39桁のTRY_CAST、NULLの計30式を追加した。SELECT・VIEW・CTASの値とArrow型、VIEW・表のDESCを検査。Snowflake実機では未照合。

## 回帰と独立確認

既存738式と追加30式をローカル実行。7-04の保存結果と比較した518式中、差はUUID_STRING、GETDATE、SYSDATEの値だけ。Rust 301件成功（1件無効）、Edge 725件成功（4件スキップ）、Pythonクライアント118件と世代・再開・BI関連23件成功。dbt型契約、Clippy、型検査、Ruffも通過。

Antigravityの初回指摘を受けて、読取りロック競合の分類、クエリ終了時点からの期限計算、変換対象の構文木による限定を実施。1億件統合を再実行した。終了時刻の書込み競合は次の掃除までメモリで保留する。その間にEdgeが再起動すると早期失効し得る。期限切れ記録と未解除の整数モード設定の削除は今後の課題。

再レビューはREQUEST_CHANGES。追加の1件について、独自構文の解析失敗時には通常のディスパッチに委ねるよう修正。独自構文での38桁変換は保証しない。修正後にCREATE WAREHOUSE FORECASTを含むNative型試験、第24・26～29次、Rust SQL、Edgeを再実行し合格。最終修正後の第三者承認は未取得。
