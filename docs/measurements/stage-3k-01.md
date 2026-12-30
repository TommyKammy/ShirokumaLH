# 3K-01　数値文字列とローカル時刻の共通型

## 基準と再現

PR #146統合後の `ae56957` を基準とした個人開発用Nativeの隔離試験。既存348式の後に[第十七次48式](../../scripts/stage3k_gap.py)を実行する。値だけでなくPythonの型と日時のISO表記まで比較する。数値文字列33式、日時12式、TRYと極値の対照3式。変更前は9/48一致。39件の差には型だけの差も含む。Snowflake実機との比較ではない。

- [COALESCE](https://docs.snowflake.com/en/sql-reference/functions/coalesce) の暗黙変換を参考に、文字列と固定小数・整数では小数5桁以上を確保する。ローカル実装は整数部の要求と小数部の要求の和が38を超えると精度38で小数部を優先。例えばNUMBER(38,5)に入らない整数は失敗させる。整数と整数表記の定数だけなら従来のBIGINTを維持する。浮動小数との混在はこの規則の対象外。
- [Snowflakeの日時型](https://docs.snowflake.com/en/sql-reference/data-types-datetime)を参考に、時差付きの保存値とNTZを選択する式では、NTZをセッションの現地時刻として解釈する。ニューヨークの冬の正午は17時UTC、夏の正午は16時UTCになる。保存済みの時差は保持する。COPYの時差なしParquet読取りは従来のUTC解釈を維持。
- [モデル検査](../../scripts/stage3j_types.py)ではCTAS・VIEW・dbt生成モデルを元表とJOINし、Arrowの精度・スケール、DB-APIの値と時差を検査する。dbtの管理処理はDuckDB、モデルのCTASはNativeで実行する。

同一ソースでreleaseサーバーとEdge用Wasmを用意し、dbt Core・PyArrowを含むローカル環境で実行する。

```sh
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 LH_STORE_TMPFS=1 SHIROKUMA_DECODED_CACHE_MIB=128
bash scripts/stage3f-native.sh --isolated --compat78 /tmp/compat-3k.json
bash scripts/stage3f-native.sh --isolated --type-contract
```

00aの正式採取と3Eは対象外。新しい式は測定対象を増やすものであり、全SQLの互換率には換算しない。

## 独立レビューと是正

初回6件、再レビュー2件を採用。MERGEがセッションの設定を引き継ぐようにし、COALESCEをCASEへ展開する前に数値の共通型を適用した。実表のMERGEで文字列12.375に1を加えた13.375と、NULLの代替値に1を加えた2を再読取りする。冬と夏のNTZ列からTZ列への代入も同時に検査する。

空文字・符号のみの入力はInvalidValueForType、範囲外の有効な数値はNumericValueOutOfRange。巨大な仮数の折り返しを防ぐため、固定小数点の検査付き変換を再利用した。整数への変換は全候補を分類してから行う。例えばBIGINT上限を1超えた定数は、整数だけなら範囲エラーだが、小数文字列やVARCHAR列が混在してNUMBER(24,5)に収まるなら値を保持する。最後の2件は再確認で追加指摘なし。

## 個人開発向け判定

実装と試験の最終候補 `fc40130` で既存348式と追加48式が一致。Rust対象395件成功、既存の無視指定1件。CTAS・VIEW・JOIN・MERGE、dbt生成モデル1件、DB-APIとArrowの型検証に成功。照合器の回帰70件が成功。3K-01はローカル完了、3K-02に移行可。浮動小数混在、汎用の条件式すべて、Snowflake実機との差分はこの判定に含めない。
