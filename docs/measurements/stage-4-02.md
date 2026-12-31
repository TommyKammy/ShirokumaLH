# 段階4-02 ローカル Python 分析

[再現手順](../../samples/quickstart/README.md) · [Notebook](../../samples/quickstart/analysis.ipynb) · [照合コード](../../scripts/quickstart_analysis.py)

Python 3.11、DuckDB 1.4.3、PyArrow 27.0.0、Pandas 3.1.2、Polars 2.2.0、SQLAlchemy 1.4.54 を使用。ローカルの一時 Native 環境で、Arrow、Pandas、Polars の各ページ取得（256行指定）と SQLAlchemy の結果を個別に DuckDB と照合した。

|入力|明細行数|金額 NULL|検査用小数 NULL|集計行数|4経路の照合|両 DataFrame の再集計|
|---|---:|---:|---:|---:|---|---|
|合成売上|1,000|10|19|4|一致|一致|
|NYC TLC Yellow Taxi 2019-01 先頭標本|10,000|0|99|4|一致|一致|

対象は ID、区分、セント換算金額、101行ごとに追加で NULL を置く DECIMAL(38,2) 検査列。各実行で38桁の小数上限と全行 NULL の BIGINT も照合した。列名は小文字化し、行順、値、NULL 位置、Arrow 論理型、DB-API 型と Python スカラー型・小数スケールを確認した。DataFrame 独自集計も Arrow に変換して値・型・NULL 位置を比較した。TLC 原本全列、任意の型、SQLAlchemy 2 系、大規模時のメモリ上限は対象外。

## 回帰

- Python クライアント、dbt、stage3n_fault で123件合格。
- Superset 6.1.0、JupySQL 0.11.1 を含む BI 試験で21件合格。依存ライブラリの警告3件あり。
- Quickstart の単体試験4件合格。型、NULL位置、行数、値、小数スケールの異常を検出。
- `make demo-test` で更新、CLONE、Time Travel、Stream、確定応答喪失時の二重反映防止を確認。

00a 正式採取は承認待ち。段階3E は凍結中。

## 独立レビュー

Antigravity（Gemini 4 Neon xHigh）が実装差分をレビューし、承認。軽微な指摘4件のうち、extras の明示、カーネルのユーザー設定分離、再集計時の型・NULL 照合を採用した。出力削除については、分析後の閲覧と利用者による編集を考慮し、既存のキャッシュ削除とは分離して保持する。生成時は出力先ディレクトリのシンボリックリンクを拒否する。
