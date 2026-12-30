# 3L-02　増分集計と自動更新

個人開発の単一Native向け。比較元は6e22f04、実装・試験は234ad65〜1e53324。00a正式採取、3E、外部接続・課金を含まない。

## 実測したボトルネック

[3L-01の型付き明細](stage-3l-01.md)と同じ1,000万行・50万行単位の配置。削除・NULL移動・金額訂正に続き、同じ期間4の先頭から指定件数の金額に1を加えた。更新1件につき旧値と新値の2行がStreamに出る。

| 変更件数 | 単独Stream読取り 旧→新（秒） | dbt増分 旧→新（秒） | 新版の全再構築（秒） | 新版の変更なし再実行（秒） |
|---:|---:|---:|---:|---:|
| 1 | 1.015 → 0.562 | 1.682 → 1.183 | 0.757 | 0.241 |
| 50,000 | 1.072 → 0.571 | 2.538 → 1.183 | 0.744 | 0.288 |
| 500,000 | 2.013 → 0.721 | 2.204 → 1.293 | 0.818 | 0.285 |

単独読取りは消費しないCOUNT(*)。dbt時間はモデル実行から結果読戻しまで。各条件1回で別のビルドや回帰試験と一部並走した。旧版の5万件時は全再構築も2.105秒を要したため、短縮率を一般化できない。旧版は3L-01のモデルに同じ変更量の試験を追加。新版は補助列を含む。

新版のMERGE内部では、順にStream復元563・558・648ms、集計と結合の計画作成から取得まで9・11・24ms。別々に計測し、書込み・確定・dbt起動はこの内訳から除いた。変更が1件でも変更ファイルの両端を復元する負担が大きい。次に行ID索引・更新位置情報の利用を比較する。全再構築との自動切替はオフセット整合性を確保できるまで行わない。

## 実装と一致判定

- [Stream](../../crates/engine/src/stream.rs)は標準モードでポリシー・時差変換が不要な場合、行の二重復元を省き、行ID順に両端を照合。ポリシー、時差変換、追記専用は既存処理を維持。
- [MERGE](../../crates/engine/src/merge.rs)は型解析後のスキーマで代入式を準備する。SUMがDECIMAL(38,0)に拡張される前のBIGINTで式を組んでいた問題を修正。集約値を直接加算して9から16となることを確認。
- [dbt](../../scripts/stage3l_mart.py)は明細の再結合をやめ、INSERTを正、DELETEを負として件数・金額・非NULL金額件数を集計する。合計0と全件NULLを区別し、残り0件なら集計行を削除。5回とも190行の期間・商品・件数・純売上・非NULL件数と列記述が全再構築・空差分再実行に一致。先頭4列はPython独立計算とも照合。初期構築中の書込みは想定しない。

## Dynamic Tableの限定仕様

[Pythonクライアント](../../clients/python/shirokumalh/dynamic.py)の専用APIでDDLを解釈し、Nativeの管理表・標準Stream・MERGEで更新する。通常のSQLエンドポイントへの直接DDL、サーバー常駐、複数ワーカー、依存グラフ、目標遅延の保証は未対応。通常のSQLで出力表を直接更新しないこと。専用の永続ファイルと同じNative接続先を使用する。

```python
from threading import Event
from shirokumalh.dynamic import DynamicTable

dt = DynamicTable(conn, "totals.sqlite")
dt.execute("""CREATE DYNAMIC TABLE CD.S.TOTALS TARGET_LAG='60 SECONDS'
WAREHOUSE=CW AS SELECT id, COUNT(*) AS lines, SUM(amount) AS net
FROM CD.S.ITEMS GROUP BY id""")
print(dt.execute("SHOW DYNAMIC TABLES"))
dt.execute("ALTER DYNAMIC TABLE CD.S.TOTALS REFRESH")
stop = Event()
dt.run(stop)  # 別スレッドからstop.set()で停止
```

対象は完全修飾した1入力・1出力、単一キーと指定のCOUNT・SUM。毎回原本を集約し、変更キーの結果を置換する。上記のdbt符号付き差分とは異なる方式。SHOWのrefresh_ageは最後に成功した更新の開始からの秒数で、入力のイベント遅延とは異なる。初期作成は複数DDLのため途中停止時の自動復旧対象外。再起動時はCREATEを省く。

[統合試験](../../scripts/stage3l_dynamic.py)は1秒周期で自動更新を開始し、確定直前・直後にSQLエンジンとEdgeを停止。クライアントも別プロセスで復帰し、永続化した同じ操作IDを再送した。直前の旧操作はFAILED、直後はCOMMITTED。いずれも出力12、未消費0件を確認し、続いて手動更新で削除とNULLキー移動を照合した。独立レビューで指摘された送信前の操作ID期限切れは、確定競合と同じく新IDで1回再試行する。結果不明時は元のIDを保持する。期限切れは模擬応答による単体試験で検証した。

## 再現

3L-01と同じビルド・環境変数を用いる。

```bash
LH_DELTA_COST=1 bash scripts/stage3f-native.sh --isolated --3l-mart
bash scripts/stage3f-native.sh --isolated --3l-dynamic before
bash scripts/stage3f-native.sh --isolated --3l-dynamic after
```

回帰はエンジン単体255件、DML 24件、Stream 8件、Python 90件が合格。既定除外は計測・別環境向けのRust 4件。既存SQLは78式の値・型と第2〜18次の362式が一致。Clippy、Rust書式、Ruff、シェル構文も確認。期限切れ対応後の静的再レビューで追加指摘なし。
