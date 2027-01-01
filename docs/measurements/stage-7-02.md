# 7-02　公開世代の指定と整数の丸め

## 読取りの契約

単一NativeのGD.S売上マートを対象とする。公開者は1つで、初期世代0を用意し、次の世代の明細と集計をCLONEして検証した後に、連番をMART_DONEに記録する。公開した2表は更新・削除しない。読取り側は同じダッシュボードの更新中に一度だけ世代を解決する。

```python
# PYTHONPATH=scripts、c は GD.S を選択した DB-API カーソル
from mart_reader import pin

fact, summary = pin(c, generation=0)
rows = c.execute(f"SELECT category, COUNT(*) FROM {fact} GROUP BY category").fetchall()
totals = c.execute(f"SELECT category, n FROM {summary}").fetchall()
```

省略時は最新を選ぶ。未公開番号、負数、bool、文字列、欠番・重複のある台帳は拒否する。qualified=True は台帳の参照先を GD.S に固定する。返す表名は非修飾なので利用先でスキーマを固定する。台帳の全行を読むため処理量は公開回数に依存する。初期化済みであることと公開後の不変性は公開者が担う。物理名の直接指定はこの規約を迂回できる。任意のSQLセッションの時点固定や世代の自動回収は対象外。

## 確定と再送

- `LH_PIN_TEST=1` で `scripts/stage3f-native.sh --isolated --3l-publish before` と `after` を実行。各世代の4表の候補を準備し、売上・返金・在庫・進捗の4表とStreamを確定する。世代1の公開を進捗に連動させる。停止後は確定前なら0、確定後なら1。同じ操作IDで2回再送しても1で、次のイベントを消費しない。異なる内容の再送は競合になる。その後の4表の同時参照は世代9まで検査する。世代9の公開後、0〜9の履歴を4表すべてで再読する。
- `scripts/quickstart.sh demo-recovery` は別試験。dbt・Edge・エンジンの停止後、復旧更新と並行してdbt run-operation、Python、Supersetの2利用者が読み取る。1,000行、5分類。Pythonと各BI利用者は初回は旧28回・新3回、再試験は旧25回・新3回。切替後の旧世代参照、DuckDB照合、全再構築も合格。dbtは空の台帳とIDが1だけの台帳を許容し、切替後は両方を再読する。

## 規模別の測定

`LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 QUICKSTART_LOCKED=1 LH_STORE_TMPFS=1 LH_STORE_TMPFS_GIB=10 bash scripts/stage3f-native.sh --isolated --7-scale 10000000` と末尾を100000000に替えた実行。Python環境はQuickstartのlarge.txtとローカルクライアント。結果キャッシュを無効化し、1万行ごとに件数と金額をPythonの剰余和の式で照合。先頭1行を1増やした。全明細の行単位比較は行わない。

進捗と監査をセッション内で同時にUPDATEする。公開後に世代1のみを示す進捗行をMART_DONEビューで公開する2世代専用の試験。最初に試した2表へのINSERTはセッションの対応範囲外で拒否された。Quickstartの台帳INSERTとは別の構成である。

| 明細 | 世代1の2表CLONE | 進捗・監査の確定 | 最新解決 中央値 / p95 | 切替後の旧 / 新照合 |
|---|---:|---:|---:|---:|
| 1,000万 | 122.1 ms | 115.5 ms | 22.9 / 26.2 ms | 0.48 / 0.44 秒 |
| 1億 | 86.5 ms | 191.3 ms | 22.0 / 23.0 ms | 3.85 / 3.54 秒 |

解決は各21回。CLONE、確定、照合は各1回。確定にはBEGINと2つのUPDATEを含み、明細更新・集計再作成・検算は含めない。ビルドや他のローカル試験と一部並行した参考値。候補の検証後、進捗更新前に最新が0のままであり、1の指定が拒否されることを確認した。反復利用では、処理開始時に一度だけ解決して同じ表名を使う。

## 第26次SQL Gap

整数ROUNDで2の53乗を超える値とBIGINT最大値の桁上がり、正負の中間値、±38と範囲外、NULLを検査した。エンジンで整数をDecimal128に変換し、VIEWの型推論も合わせた。初回14式中3式でモード指定を拒否したため、解析前の型判定にも整数を追加。再試験で14式が合格し、BIGINT最小値とモード指定時のNULLを追加して17式まで確認した。整数別名5種の試験でBYTEINTのCASTだけが未解決だったため、単一の非引用BYTEINTをローカルのTINYINTと同じInt8に解決した。このCASTの範囲は−128〜127である。列による桁指定はSELECT、VIEW、CTAS経由で値とArrow型を検査した。

既存661式は7-01と同じ構成で再測定。第1〜22次518式の前回保存値との差はUUID_STRING、GETDATE、SYSDATEのみ。第23〜25次の32、90、21式も合格。Snowflake実機との照合は行っていない。

Rustライブラリ300件合格、既定除外の速度試験1件。Pythonクライアント118件、マート7件、BI 6件、dbt・DB-API型契約、SQLAlchemy、Clippy、Ruffを確認。00a正式採取は保留、段階3Eは凍結を継続。


## 独立レビュー

Antigravity（Gemini 4 Neon xHigh）による静的レビューの4件を採用。dbtは結果キャッシュを無効化し、1,500秒の期限とJinja上限内の10万回を併用する。各反復で実際に台帳、明細、集計を照会するため負荷を伴う。台帳IDと旧世代の再確認を追加し、読取りプロジェクトは毎回別の一時ディレクトリに複製してtargetとlogsを除外した。型と公開前の検査を拡張し、規模試験で初期世代の重複走査を除いた。再レビューはAPPROVE。実行確認はCodexが担当した。BYTEINTの範囲外、全中間世代での並行履歴解決は未検証。
