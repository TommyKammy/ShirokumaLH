# 6-03　データ品質と列リネージュ

## 利用方法

単一Nativeで公開処理が終わった後、書込みがない間に専用セッションで検査する。dbtのロック環境（sqlglot 30.41.0）と `PYTHONPATH=clients/python:scripts` を使う。次は同じウェアハウスを選んだ接続のカーソル c で実行する例。テーブルは事前に用意する。

```python
import json
from pathlib import Path
from quality_report import projection, run_checks

sql = "SELECT id, cents AS amount FROM GD.S.SALES"
c.execute("CREATE VIEW GD.S.AMOUNTS AS " + sql)
nodes = projection("GD.S.AMOUNTS", "VIEW", sql, c.query_id)
report = run_checks(c, ["GD.S.SALES.ID", "GD.S.SALES.CENTS"], nodes, [
    dict(table="GD.S.AMOUNTS", key="ID", column="AMOUNT", kind="required"),
    dict(table="GD.S.AMOUNTS", key="ID", column="AMOUNT", kind="range", bounds=[0, 100000]),
])
Path("quality.json").write_text(json.dumps(report))
```

- CTASは生成時のSELECTとQuery ID、dbtは成功したモデルの compiled_code と adapter_response.query_id を渡し、生成順に連結する。実例は scripts/stage6_quality.py。入力表は完全修飾、列は単純な無修飾名、大文字正規化、1入力の明示射影に限定。JOIN、ワイルドカード、集約等は対象外。全カタログの自動収集や定期起動は行わない。
- 検査は順次実行し、結果保存を有効にする。重複はNULL以外で同値の全行を数える。必須以外はNULLを除く。範囲は両端を含む。参照検査は reference に4要素の列名を指定する。実行エラー時はレポート作成を中止。複数SQLを同一スナップショットに固定しない。
- Workbenchの「品質とリネージュ」で自分が作成したファイルを開く。入力は各種256件、入力列は出力ごとに32件、ファイルは1 MiBまで。ファイルに列名・件数・条件・Query IDを含むので公開しない。値のサンプルとSQL本文は含まない。ローカルの件数と関連付けは自己申告で、サーバーが真正性を保証するものではない。
- 「違反例」は本人の保存結果を再認可して先頭20行まで表示。「検査SQL」「生成SQL」から「照会する」で本人の履歴を見る。SQLはマスク済み。検査の「プロファイル」で演算子を確認する。履歴は最長7日、保存結果・統計は期限や権限・環境変更で参照できなくなる。DDL等は計画がない場合がある。原因候補を列から絞る機能で、個別行の変更元DMLを特定しない。
- 改名・削除・型変更の影響候補には値の依存に加え、同一VIEW等の解決失敗で巻き込まれる検査を別掲。CTASの既存コピーは再作成時に影響する。検査の行キーと参照列も追跡する。

## 再現

ローカルのDocker、Chrome、ビルド済みNativeとQuickstartのdbt依存環境を使う。NYC TLCはQuickstartの検証済みParquetを共用する。試験の最後に隔離環境の列を改名し、環境ごと破棄する。

```bash
pnpm --dir apps/web build
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 QUICKSTART_LOCKED=1
export CHROME_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
uv run --no-project --isolated --python 3.11.14 --with-requirements samples/quickstart/locks/dbt.txt \
  --with ./clients/python --with-editable ./clients/dbt-adapter --with ./clients/bi --with SQLAlchemy==1.4.54 \
  bash scripts/stage3f-native.sh --isolated --6-quality
```

## 隔離試験の結果

- 合成売上1,000万行を20分割で投入。VIEWで異常を注入し、CTASを経て実際にdbtでVIEWを作成。出力1,000万行、数量NULL 1行、範囲外1行、商品参照なし1行、注文番号重複1組2行。行キーと値まで期待値に一致した。
- NYC TLCの先頭1万行についてファイル位置由来のID・支払種別・セント換算金額の全行をDuckDBと比較。金額NULL 0件、0〜100,000セントの範囲外13件。範囲はデモ用であり、該当はデータ誤りの確定を意味しない。
- 6検査の実行は初回合格時5.778秒、指摘対応後7.517秒。ロード・モデル作成・保存結果再読取りは別。全検査の保存結果と各生成・検査IDの履歴を確認。先に売上を検査してからTLCを構築した予行では保存結果を取得できなかったため、入力構築後に専用セッションで結果保存を有効にし、一括検査する順序に変更した。
- Chromeで検査結果、影響候補、売上・TLCの違反例、検査プロファイル、dbtの生成履歴を確認。品質画面のaxe対象ルールで違反なし、幅390pxでページの横あふれなし。ORDER_COPY.QTYの改名で直接依存2検査と同一VIEWの別列2検査を区別し、QUANTITYとPRODUCT_IDの両方でQTYの名前解決失敗を再現した。開発用セッションを使用し、OIDCは対象外。
- Python 5件、Web 101件、Ruff、型検査、ビルド、既存の隔離Chrome試験（--6-web）に合格。

## 独立レビュー

Antigravity（Gemini 4 Neon xHigh）の初回指摘4件を採用した。EXISTS・表関数・重複出力等の曖昧な依存を拒否し、検査種別と無関係な範囲指定を拒否して表示成功後にのみ保持する。生成側も識別子長・整数範囲・依存順を検証する。異常入力、行キー・参照先、履歴IDの単体試験に加え、別ユーザーのQA_READロールで同じWHからSELECT 1が成功し、本人履歴でADMINの検査IDが0件、保存結果がOBJECT_NOT_FOUNDとなることを確認した。

再レビューは APPROVE。条件となった別ユーザーを含む再試験も終了コード0で完了した。QA_READにはWH利用のみ付与したため、原表のSELECT権限を持つ別ユーザーの挙動までは判定しない。表単位の影響伝播は生成順に各projectionの出力を連結したレポートが対象。

**判定**　個人開発の単一Native環境で6-03を完了。6-04への移行を推奨する。00a正式採取は明示承認まで保留し、3Eは凍結を継続する。
