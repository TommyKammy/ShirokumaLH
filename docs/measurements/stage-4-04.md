# 段階4-04　第23次 SQL Gap 分析

段階3Fの固定仕様に対するローカル Native の追加検証。比較元は 1581769。Snowflake の公開仕様に基づく期待値を使用し、Snowflake 実機や段階3E は使用していない。

## 第23次の結果

|項目|式数|修正前の不一致|修正後の不一致|
|---|---:|---:|---:|
|FLATTEN とネストした JSON|8|8|0|
|数値リテラルと暗黙変換|12|4|0|
|日時型と別名|12|6|0|
|合計|32|18|0|

[検査コード](../../scripts/stage4_sql.py)で結果の並び、値、NULL、Python スカラー型を照合する。固定小数の内部値・精度は別途 Rust で検査する。データ型の全組合せや書式の完全互換を意味しない。

- [FLATTEN](https://docs.snowflake.com/en/sql-reference/functions/flatten) は TABLE と相関 LATERAL の両方で PATH と MODE の文字列リテラルを受け付ける。配列添字、引用キー、ドットを含むキー、日本語、再帰時の親、JSON null、OUTER の欠落行を検査した。オブジェクトだけ、配列だけ、両方の展開を指定できる。既存の単純な非再帰オブジェクトの出力は括弧表記を保つ。動的パス式や任意の JSONPath 文法は対象外。
- [COALESCE](https://docs.snowflake.com/en/sql-reference/functions/coalesce) は固定小数・整数と混在する文字列定数の指数、小数位置と有効桁を考慮する。符号付き64ビット整数に収まらない定数は最大38桁の固定小数へ拡張する。文字列列には従来の小数5桁の規則が残る。スケール上限は37。範囲外の定数は評価時にエラーにする。選択されない枝と0行の検索はエラーにしない。
- [日時の単位](https://docs.snowflake.com/en/sql-reference/functions-date-time)は DATEADD の複数形・略称を拡張。従来の m は月から分へ変更した。月は mm または month とする。月末と閏日、日付から時刻を伴う型への変化を確認した。

## 生成 SQL

[生成・実行手順](../../scripts/stage4_generated.py)は売上、顧客、在庫の3マートに同一の閏日境界を設ける。生成後の文字列の手直しを挟まず、専用 dbt アダプターでビュー1件とテーブル3件を実体化する。SQLAlchemy Core のバインド変数付き集計3件を実行し、Superset の保存チャートで3マートそれぞれに日時範囲フィルターと日・月・年・時の集計を適用する。結果は「雪」の2行、金額90、訪問7、在庫変化−2と時間別の内訳で判定する。

## 再現方法

[Quickstart](../../samples/quickstart/README.md)と同じローカル環境と release ビルドを使用する。生成 SQL の検証には Superset 6.1.0、SQLAlchemy 1.4.54、clients/bi の方言を導入した Python を LH_BI_PYTHON に指定する。perf は NYC TLC の2019年1月・2月分を取得する。ダウンロード条件は Quickstart を参照。gap のみであれば公開データの取得は不要。

```sh
make demo-build
export LH_RELEASE=1
uv run --no-project --python 3.11 --with duckdb==1.4.3 --with pyarrow==27.0.0 bash scripts/stage3f-native.sh --isolated --4-sql gap
uv run --no-project --python 3.11 --with ./clients/python --with-editable ./clients/dbt-adapter bash scripts/stage3f-native.sh --isolated --4-generated
uv run --no-project --python 3.11 --with duckdb==1.4.3 --with pyarrow==27.0.0 --with 'pyiceberg[pyarrow]==0.12.0' bash scripts/stage3f-native.sh --isolated --4-sql perf
```

## 1,000万件の回帰評価

NYC TLC の先頭1,000万件から ID、支払区分、セント換算の金額を取得。ローカル Native で結果キャッシュを無効にし、各 SQL を4回実行して毎回 DuckDB と照合した。表は初回を除く3回の中央値（ミリ秒）。計測範囲は Python での実行開始から全結果取得まで。入力作成と DuckDB の計算は含まない。

|SQL|変更前|開発中|単独再測定|レビュー修正後|修正後と変更前の差|
|---|---:|---:|---:|---:|---:|
|支払区分ごとの件数と合計|82.8|87.2|83.4|87.7|+4.9|
|ID 500000〜550000 の件数と合計|39.3|41.5|40.9|41.2|+1.9|
|区分別 COUNT(DISTINCT cents)|78.6|87.0|80.1|81.8|+3.2|
|区分別 DECIMAL(38,2) 合計|78.7|90.0|79.5|78.9|+0.2|

開発中の測定は他の作業と重なったため単独でも測定した。単独再測定でも全項目で中央値が増えた。試行回数が少なく恒常的な回帰かは未確定。新しい FLATTEN や文字列の暗黙変換そのものの負荷はこの4件では測っていない。

## 判定

ローカルの対象範囲で合格。第1〜22次518式と第23次32式を再実行し、計550式が一致した。生成 SQL は dbt 4モデル、SQLAlchemy 3件、Superset 15件が合格。Rust は engine の lib と numeric で294件合格、計測用1件除外。Python はクライアント、dbt、障害試験で123件合格。

Antigravity（Gemini 4 Neon xHigh）の初回指摘5件を反映し、差分の独立再レビューで承認を得た。追加で非NULL列の3行に対する COALESCE と空白・二重引用符を含むキーの解析も回帰試験に含めた。極端な指数の全範囲は未検証。性能は区分別集計の中央値が変更前より4.9ミリ秒増えており、段階4-05でも同じ条件で追跡する。
