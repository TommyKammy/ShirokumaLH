# 7-03　公開世代と同時参照

## 利用範囲

単一ホストのGD.Sで、同一のローカル台帳を使う公開者と読取り側を対象とする。7-02のMART_DONEは変更しない。既存マートを自動移行する処理はない。

```python
# PYTHONPATH=scripts。c は GD.S を参照できる Native DB-API カーソル
from mart_generation import History, Session

history = History("/path/to/private/catalog-directory")
with Session(history, c) as session:
    generation = session.execute("USE GENERATION LATEST")
    detail = session.execute("SELECT category, SUM(cents) FROM FACT GROUP BY category")
    totals = session.execute("SELECT category, total FROM SUMMARY")
    session.execute("USE GENERATION 0")
    previous = session.execute("SELECT * FROM SUMMARY")
    session.execute("UNSET GENERATION")
```

USE GENERATIONはこのPythonセッションが解釈する。通常のSELECTの先頭にFACT・SUMMARYのCTEを付けてNativeに送り、結果を全件取得する。接続先を跨ぐ参照、一般のSQLクライアントからの直接指定、任意表のセッションスナップショットは対象外。物理名の直接参照や別接続からのDDLを防ぐ権限機能ではない。セッションは読取り側ごとに用意し、結果の取得完了まで保持する。

## 公開と回収

1. カタログごとに永続的な専用ディレクトリを1つだけ使う。異なるホスト間の同期、台帳の紛失、手動での台帳・ロックファイル削除は扱わない。
2. 公開者は操作ごとにUUIDを発行し、`pair(op)` の2表を作る。明細を固定してからその集計を作り、一致を検証する。公開後に上書きしない。操作IDと入力内容の対応は呼出元で保存する。
3. `history.publish(base, op, payload, verify)` のbaseは前世代、初回は−1。payloadには同じ入力と判定するための不変の識別子を渡す。verifyは候補2表の名前を受け、不正なら例外を送出する。同じ操作の再送ではverifyを再実行せず確定番号を返す。古い世代を基にした別操作はConflictとなり、再計算が必要。SQLiteトランザクションによる世代の切替と操作記録を一体化した。Native上の候補DDLとSQLite間の分散トランザクションは行わない。競合で負けた候補や公開前の孤立表は呼出元の管理となる。
4. `history.collect(keep, drop)` は最新keep世代以上を残す。読取り側の共有ロックを確認して未使用の旧世代を先に参照不可にし、冪等なDROP TABLE IF EXISTSを各表に適用する。中断した場合は再実行できる。操作記録を残すため、回収後の再送でも世代は復活しない。DROP後の履歴保持やIcebergファイルの物理回収は別処理。

## 履歴の検索

`python3 -B scripts/stage7_index.py` で同じSQLite上の全行取得と連番検査、索引を用いた最新・番号指定を各31回測定。単位はミリ秒、中央値 / p95。索引側はファイルロック取得を含む。

| 台帳行数 | 全行検査 | 最新 | 番号指定 |
|---:|---:|---:|---:|
| 1,000 | 0.277 / 1.012 | 0.146 / 0.468 | 0.200 / 0.779 |
| 100,000 | 20.312 / 21.929 | 0.135 / 0.198 | 0.141 / 0.660 |

合成台帳の局所測定。10万世代分のIceberg表は作成していない。全履歴の整合性検査は読取り時に実行せず、公開時の連番制約を前提とする。

## 統合試験

`scripts/stage3f-native.sh --isolated --7-live 100000000` を使用。Quickstartのlarge.txtとPythonクライアント、LH_BI_PYTHONにSuperset環境を指定。LH_RELEASE、SHIROKUMA_SESSION_TX、QUICKSTART_LOCKED、LH_STORE_TMPFSを1、LH_STORE_TMPFS_GIBを10に設定した。変更は4分類のうち先頭1行の金額を1増やすUPDATE。期待値は行IDの剰余周期から独立に算出した。100万件でも予行した。

| 1億件の初回試験 | 利用者1 明細 / 集計 ms | 利用者2 明細 / 集計 ms |
|---|---:|---:|
| 更新中 | 6220 / 193 | 6001 / 336 |
| 公開者が確定直前に終了 | 6218 / 65 | 6290 / 35 |
| 公開者が確定直後に終了 | 69 / 70 | 73 / 61 |
| 新世代 | 5470 / 71 | 5476 / 59 |

Supersetの実チャートAPIを2アカウントから並列実行。各1回の測定で、チャートキャッシュを使わない。Native側のキャッシュや他のローカル作業の影響を含む。チャートには世代別の物理表を登録し、SQLセッションが旧世代を保持した。初回は整数別名の修正前に起動したNativeを使用。

公開者の子プロセスがSQLite確定の直前・直後で即時終了する。再接続で順に世代0・1を確認し、同一操作の再送で1を維持。参照を解放して旧2表をDROPし、新世代を再読した。別試験として `LH_PIN_TEST=1` と `--3l-publish before` および `after` で小規模の4表とStreamのNative・Edge強制停止を再検証した。1億件でのエンジン強制停止は実施していない。

## 互換性と回帰

第27次では6種の整数別名について、旧上限の近傍と符号付き64ビット境界をTRY_CASTで検査した。30式合格。VIEW・CTASの値とArrow型も確認。第1〜22次518式は7-02の保存結果からUUID_STRING、GETDATE、SYSDATEだけが変動した。第23〜26次の32、90、21、17式も合格。累計708式はローカルの期待値に対する試験で、Snowflake実機と比較した互換率ではない。

Rustライブラリ300件合格、速度計測1件は既定除外。Pythonクライアント118件、マート11件、BI 6件、dbt・DB-API型契約、SQLAlchemy、Clippy、Ruffが合格した。00a正式採取は保留、段階3Eは凍結継続。


## 競合と独立レビュー

`PYTHONPATH=scripts python3 -B -m unittest test_mart_generation` で同じbaseを使う8スレッドを同時に開始し、別々のSQLite接続で1件だけが成功することを確認した。検証失敗のロールバック、操作ID再利用、回収途中の例外と再開も確認。実データ8組の同時作成時間は測定していない。

Antigravity（Gemini 4 Neon xHigh）の初回指摘3件を採用した。

- DROP中は回収処理間のロックだけを保持し、SQLiteの書込みロックを解放する。DROPコールバック内で最新世代の新規参照が成功し、回収中の世代が拒否されることを確認した。
- 新しい世代の共有ロックを取得してから元のロックを解放する。存在しない番号への切替が失敗しても元の世代を保護し、同じ世代への再固定も検証した。
- Supersetの2利用者のリクエストを待ち合わせてから、同じクライアントで新しいチャートを登録する。

独立再レビューはAPPROVEで3件とも解消。実行試験はCodexが担当した。verifyは書込みロック内で動くため重い照合は事前に済ませる。Supersetは自動的に世代のロックを取得しないため、チャート取得中は呼出元が該当世代を固定する。

| 修正後の1億件再試験 | 利用者1 明細 / 集計 ms | 利用者2 明細 / 集計 ms |
|---|---:|---:|
| 更新中 | 7856 / 385 | 7841 / 254 |
| 確定直前に終了 | 7220 / 110 | 7244 / 95 |
| 確定直後に終了 | 84 / 65 | 66 / 77 |
| 新世代 | 7278 / 103 | 7338 / 71 |

整数別名修正後のバイナリとレビュー修正後の読取り・回収コードで再度合格。前後の測定で実行条件やキャッシュ状態を揃えていないため、差を修正の効果とは判定しない。単一ホストの実験範囲で7-03を完了とする。
