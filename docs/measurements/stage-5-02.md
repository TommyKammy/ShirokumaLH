# 5-02　第24次 SQL Gap とクライアント間の型照合

Apple Silicon Mac の隔離した単一 Native で、変更前の e451e0e と変更後の 4716681 を測定した。期待値は既存の互換試験とローカル仕様による。Snowflake 実機との比較や互換率の推定は行っていない。

## 結果

| 対象 | 結果 | 判定方法 |
|---|---:|---|
| 第1〜22次 | 518/518 | 変更前後とも通過。保存結果が異なるのは UUID_STRING、GETDATE、SYSDATE の値のみ |
| 第23次 | 32/32 | 第20〜22次の再実行分は重複計上しない |
| [第24次](../../scripts/stage5_sql.py) | 62/62 | 正常系は値、Python 型、Arrow 型を確認。異常系はエラーコードを確認 |
| dbt | 2/2 | view と table を作成し、成功ステータスとクエリ ID を確認 |
| SELECT、VIEW、CTAS、JOIN | 4経路 × 2クライアント | 7列の固定期待値を Python DB-API と SQLAlchemy で照合 |

dbt は作成したリレーションを読み戻した。VIEW と TABLE は DESC の論理型も比較した。SQLAlchemy はドライバの description で NUMERIC の精度とスケール、日時型を照合した。Arrow のデータ型は Python クライアントで取得した。型付き NULL を含む。列の nullable 属性の同一性は判定外。

## 是正と範囲

- [ROUND の丸めモード](https://docs.snowflake.com/en/sql-reference/functions/round)を明示した固定小数点の計算を追加した。正負の中点、負の桁位置、同じ式内の異なるモード、38桁超過を検査した。Decimal128、定数スケール -38〜38、文字列リテラルのモードに限定する。元のスケールを超える桁のゼロ埋めはしない。
- NUMBER(p,s) 同士の四則演算、ROUND、TIMEADD、TIMESTAMPADD、3引数 CONVERT_TIMEZONE の VIEW 型推論を改善した。以前は丸めや乗算が UNKNOWN になった。全ての混合型、任意の式、動的な桁指定への対応は残る。
- NULL の日時変換、TIMESTAMP_NTZ への TRY_CAST、不正な変換の分類を修正した。NY の春の欠落時刻は INVALID_VALUE_FOR_TYPE、秋の重複時刻は先の時刻を選ぶローカル仕様とした。2024-11-03 01:30 は UTC 05:30 に対応する。夏時間の選択規則は Snowflake 実機未照合。
- COALESCE の暗黙変換で指数が整数範囲を超える正しい数値表記と不正な表記を区別した。前者は NUMERIC_VALUE_OUT_OF_RANGE、後者は INVALID_VALUE_FOR_TYPE。
- JOIN は明示した列を参照した。修飾付きワイルドカードは初回の tt.* で Invalid qualifier TT を観測し、本判定に含めていない。

## 独立レビューと追加試験

Antigravity の初回レビューで挙がった4件を採用した。

1. モード指定付き ROUND が実行時まで残らないよう、未対応の型や動的な桁指定は計画時に拒否する。通常の結果、WHERE FALSE、LIMIT 0 で確認する。
2. NULL 桁指定で左辺を捨てず、ゼロ除算や不正な CAST のエラーを伝える。型付き NULL も処理する。
3. 40式に17式を追加した。さらに4行で2モードを併用し、別の7列で四則演算のうち加減除、桁指定別の丸め、TIMESTAMPADD の DESC を VIEW と CTAS で比較する。
4. 四則演算以外の二項式では今回追加した VIEW 型推論を起動しない。

再レビューも REQUEST_CHANGES だった。DOUBLE のエラー分類は並行して修正済み。残りの指摘に対し、型付き NULL の桁指定を整数に限定し、TRY_TO_TIMESTAMP_NTZ を読取り関数として登録して論理型を追加した。5式を追加し、通常の Rust テストと Native で検査する。最終試験では DATE 型の NULL 桁指定を INVALID_VALUE_FOR_TYPE、DOUBLE のモード指定を FEATURE_NOT_SUPPORTED として検出した。America/New_York セッションで文字列列の正常値・不正値・NULL を VIEW と CTAS で読み戻した。最終修正の第三者承認は未取得。

残件は TIMESTAMP_NTZ(p) の TRY_CAST、極端な負指数とゼロ仮数の扱い、書式変換全般のエラー分類の追加検証。明示モードの動的スケールはサポートしない。

## ローカル再測定

Quickstart のビルド要件と Docker を用意し、リポジトリ直下で実行する。各回で専用の環境を起動する。00a 正式採取および段階3E は対象外。

```bash
QUICKSTART_LOCKED=1 bash scripts/quickstart.sh build
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 QUICKSTART_LOCKED=1
run_native_sql() {
  uv run --no-project --isolated --python 3.11.14 \
    --with-requirements samples/quickstart/locks/dbt.txt \
    --with ./clients/python --with-editable ./clients/dbt-adapter \
    --with ./clients/bi --with SQLAlchemy==1.4.54 \
    bash scripts/stage3f-native.sh --isolated "$@"
}
work=$(mktemp -d)
run_native_sql --compat78 "$work/compat.json"
run_native_sql --4-sql gap
run_native_sql --5-sql
```

## 判定

4716681 で既存550式と追加62式、dbt 2モデル、4経路の照合が通過した。Rust ライブラリは engine 264件、sql 24件が通過し、ローカル計時専用1件は既定で除外。開発中の回帰試験では SQL 統合試験を含む204件（ライブラリ24件を含む）、Python・dbt関連190件、Quickstart関連29件も通過した。ローカル検証の範囲で次工程へ進める。全SQL互換、外部レビュー承認、公開判定は含まない。
