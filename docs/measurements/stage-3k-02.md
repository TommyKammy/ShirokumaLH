# 3K-02　半構造化データと注文JSON

個人開発用Native、基準 5683e7a。[第十八次の測定スクリプト](../../scripts/stage3k_json.py)を使用。初回40式は6式一致、32式で未登録関数、日時変換2式で最適化時の型不一致が発生した。独立レビュー後の4式は変更前の分母には含めない。

## 評価範囲

- [OBJECT_CONSTRUCT_KEEP_NULL](https://docs.snowflake.com/en/sql-reference/functions/object_construct_keep_null) と通常版でSQL NULL値の扱いを分ける。キーがSQL NULLなら省略。OBJECT_DELETEは複数キーを扱う。
- [STRIP_NULL_VALUE](https://docs.snowflake.com/en/sql-reference/functions/strip_null_value) は最上位のJSON nullだけをSQL NULLにする。文字列の「null」や配列の内部にあるJSON nullはそのまま残す。欠損キーはパス抽出でSQL NULLになるため、抽出後に元の欠損理由を復元する機能はない。
- [ARRAY_CONSTRUCT_COMPACT](https://docs.snowflake.com/en/sql-reference/functions/array_construct_compact) はSQL NULLを省略。ARRAY_CATは配列の順序を保つ。数値は元のJSON数値表現で扱い、38桁整数と小数18桁を含む38桁の固定小数を照合。
- [FLATTEN](https://docs.snowflake.com/en/sql-reference/functions/flatten) は既存の複数LATERAL展開に真偽値リテラルのOUTERを追加。空の配列からの補完行と、配列内のJSON nullを区別する。
- 日時はJSON文字列として保存し、取出し時に明示変換。直接投影する式では最適化で文字列が定数になっても計画時の型を維持する。

## 販売と返金の検査

3注文、2商品、7明細。注文1には同じ商品を異なる単価で2行含め、片方は部分返品を2回行う。注文2は全量返金、注文3は返品なし。注文IDと配列の明細番号で区別し、明細と返品を2段で展開してCTASする。返品が空の明細を残し、複数回の返品による販売数量の二重計上を避ける。別途登録した構造化明細と全列・全行を比較し、集計を固定期待値でも照合する。

| 商品 | 売上 | 返金 | 純売上 | 在庫増減 |
|---|---:|---:|---:|---:|
| 氷 | 3,375 | 1,125 | 2,250 | -6 |
| 雪 | 9,750 | 5,500 | 4,250 | -4 |

金額は最小通貨単位の整数。返品を全数再入庫する想定。在庫は増減量であり、倉庫別残高や引当状態はこの試験に含めない。JSON原本を再読取りして38桁の注文番号とマイクロ秒・時差を含む注文時刻も確認する。大規模な増分・全再構築比較は3K-04に残す。

## 再現手順

[3K-01](stage-3k-01.md)と同じ環境・コマンドで実行する。--compat78 は第十八次と注文マートまで実行し、--type-contract は日時の列名・Arrow型と既存dbtモデルを検査する。Snowflake実機との比較、00a正式採取、段階3Eは対象外。

## 独立レビュー

初回5件を採用。NVL2の戻り値を二重にJSON化する問題と、VARIANT文字列のキーに引用符を含める問題を修正。括弧付き日時リテラルの固定時差型と投影名を保持し、OUTER補完行でもTHISのサイズを既存の64 MiB制限に含めた。再レビューで列名の修正がORDER BY 1を伴う場合に不足していたため、並べ替えの有無を組み合わせて検査。該当箇所の最終静的確認で追加指摘なし。

位置引数による構築を対象とし、OBJECT_CONSTRUCTのワイルドカード、FLATTENの再帰・MODE・PATHオプションは未対応。SQL NULLとJSON nullの区別は文字列化や型変換を行う前のVARIANT列・式で検査した。オブジェクトのキー順の互換性は保証しない。

## 開発判定

実装・試験候補 b4daaef で既存396式と新規44式が一致。Rust対象397件通過、既存の無視指定1件。照合器回帰70件、dbt生成モデル、Python・Arrow型検証、注文7明細と2商品集計の照合が成功。個人開発向け3K-02完了。次は3K-03の分析SQL自動最適化を推奨。
