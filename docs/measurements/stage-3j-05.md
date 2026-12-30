# 3J-05　第十六次SQL差分と開発判定

## 測定方法

変更前の8ff1b37で既存309式を再測定し、309式一致。第十六次の初回32式は11式一致、21式不一致。内訳は未登録の関数を含む15式、NULL伝播4式、小数の丸め1式、DATEが日時になる1式。レビュー後に先頭文字列、INTERVAL、日時の複合式など7式を追加した。変更前後の比較対象は共通の32式に限る。

ローカルの期待値との照合。Snowflake実機との比較や全SQLの互換率には換算しない。既存の照合規則は維持し、第十六次はPythonの型と日時のISO表記も比較。初回修正では同一瞬間の比較だけが通り、勝った値の -03:30 が +05:30 に変わったためである。

- 通常の最大・最小はNULLを伝播する。除外版はすべてNULLの行だけNULLにする。文字列先頭で数値やDATEを含む場合は文字列で比較する。[GREATEST](https://docs.snowflake.com/en/sql-reference/functions/greatest)、[LEAST_IGNORE_NULLS](https://docs.snowflake.com/en/sql-reference/functions/least_ignore_nulls)
- 文字列と固定小数のCOALESCEでは、文字列用に整数13桁・小数5桁を見込み、共通精度が38桁に収まる場合に広げる。全リテラルの型決定や38桁超の共通型は残件。[COALESCE](https://docs.snowflake.com/en/sql-reference/functions/coalesce)
- DATE入力の月初はDATEで返す。日時の比較は瞬間で行い、異なる時差の入力では選択した元の時差も維持する。[DATE_TRUNC](https://docs.snowflake.com/en/sql-reference/functions/date_trunc)
- 3行の表から小数、月初、異なる時差、NULLを含む式をCTAS・VIEW・dbtモデルで実行。それぞれ元表にJOINし、Arrowのdecimal128(12,3)、date32、UTC時刻と分単位の時差の構造体、Python値を確認。dbt Coreのrun-operationに加え、変数を展開したモデルのコンパイル結果と実際の作成表を検査。DuckDBはdbt管理用、専用マクロのマーカー付きSQLをNativeに送る。汎用dbtアダプターの認定は対象外。
- 独立レビューの5件を採用。間隔演算の再計画、列からの時差変換、文字列先頭の比較、DATE_TRUNCと小数リテラルのVIEW推論を是正。静的に決まらない型はUNKNOWNを残す。

再レビューで4件を追加。異なる時差の極値とNTZを組み合わせたCOALESCE、日付切捨て後の1時間加算、VARCHAR先頭でDATEを比較する式、ニューヨークの冬・夏のNTZ列をTZに変換した場合を検査した。日未満の成分を持つINTERVALリテラルと、時刻成分を取り得る動的な間隔ではDATEを日時に昇格する。列の加減算・逆順加算・NULLを回帰試験で確認。セッション時差に依存する暗黙のNTZ補完は次の検証対象。

## 再現

ローカルのreleaseサーバーとEdge用Wasmを同じソースからビルドする。Python環境に既存のdbt・PyArrow依存を入れて実行する。

```sh
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 LH_STORE_TMPFS=1 SHIROKUMA_DECODED_CACHE_MIB=128
bash scripts/stage3f-native.sh --isolated --compat78 /tmp/compat-3j.json
bash scripts/stage3f-native.sh --isolated --type-contract
```

## 判定と残件

既存309/309、新規39/39。Rustのengine単体250、numeric 29、scan_pruning 21、SQL単体24、control 69が通過。既存の無視指定1件。再レビューの4件は修正後の独立確認で追加指摘なし。dbt Core 1.12.8でモデル1件成功。単一Nativeでの個人開発向け3Jは条件付き完了、3K着手を推奨。

過去の3J計測を引き継ぎ、今回の再実行はSQL・型・dbtと関連回帰に限定。初回200ms・反復40msの未達、複数スタック時の通信中断の原因、演算子以外のRSS制御を継続課題にする。3J-04の偏り対策は手動SQLで、任意のJOINの自動最適化には一般化できない。00aは未採取、3Eは凍結。

1. **3K-01** 返却型と誤変換を最優先。文字列定数と列、整数・固定小数・浮動小数、38桁超、無効入力の通常変換とTRY系を分け、値・型・エラーを照合する。UNKNOWNの削減は、DESCRIBEと再読取りで同一型を保証できる範囲から進める。
2. **3K-02** 日時の多段式と半構造化データ。時差・夏時間、SQL NULL・JSON null・欠損、FLATTEN後の型をCTAS・VIEW・JOIN・dbtで比較する。
3. **3K-03** 計測済みの遅い走査と偏りのあるJOINを再測定。単独・並行で処理時間、物理I/O、RSS、退避量、切断を分け、結果一致と改善の両方を条件に最適化する。
4. **3L・3M** 増分の依存関係、品質と列リネージュ、Python・BIの型表示と実行計画を順に拡充。初期段階では共通公開の売上サンプルで全再構築との差と再送結果を確認する。
