# Snowflake互換仕様の追補

## 段階7統合版とpreview.4の適用範囲

整数別名の既定はLONGのまま。通常セッションで `ALTER SESSION SET INTEGER_MODE = 'NUMBER38'` を実行すると対象の整数列と変換をNUMBER(38,0)で処理する。[Snowflakeの整数別名](https://docs.snowflake.com/en/sql-reference/data-types-numeric)は標準で38桁となるため、既定の挙動に差がある。既存列の自動移行は行わない。

`USE GENERATION LATEST`、番号指定、`UNSET GENERATION`、`RESET PUBLICATION SESSION` は独自拡張。専用マートの読取りを固定できる。独立した任意のSELECT間や外部Icebergクライアントへの同一時点保証はない。以下の段階別数値は当時の記録とする。

## 段階7-07　配布経路

[PR #155](https://github.com/TommyKammy/ShirokumaLH/pull/155) で統合。USING・NATURAL JOINの非修飾キーは結合出力から型を決め、右表などの修飾列には外部結合のNULL拡張を適用する。世代固定時は参照するモデルだけをCTEに展開し、未参照表への権限を要求しない。公開障害試験は台帳の初期化後に停止点を有効化する。

[Quickstart](../../samples/quickstart/PREVIEW.md) の追加2工程だけで専用設定と一時台帳を用意する。固定中は通常のSELECTから利用し、プールへ戻す前に明示解除する。処理中のリセットと設定変更は拒否する。期限切れのCOMMIT・ROLLBACKは設定を復活させない。未解決の制約は[段階8](../plans/stage-8.md)を参照。

[基準仕様](snowflake-compat.md)に対する追加分。記述が異なる場合は新しい段階を優先する。

## 段階7-06 開発版

- [検証記録と段階7の判定](../measurements/stage-7-06.md)。NativeのNUMBER38モードで単純なCREATE TABLEの整数別名6種をNUMBER(38,0)に展開する。明示変換はSELECT・VIEW・CTASに加え、構文解析できるINSERT・UPDATE・DELETE・MERGEの式も対象。整数文字列と整数リテラル同士の四則演算・剰余に固定小数の変換を補う。任意の文字列列や混合スケール演算の完全互換は保証しない。既定のLONGと既存列は変えない。
- 整数設定は最終利用から30分以上経過すると、再指定または解除まで新しい通常処理を拒否する。COMMIT・ROLLBACKによる解決は設定を復活させない。独自の `RESET PUBLICATION SESSION` は世代固定と整数設定だけを解除する。実行中のトランザクションは先に解決する。

## 段階7-05 開発版

- [利用条件と測定結果](../measurements/stage-7-05.md)。専用GD.Sの公開対象を台帳ごとに1～64モデルに拡張。Node Edgeは30分以上未使用の固定を定期解除し、期限切れ後の参照は再指定まで拒否する。公開時の孤立候補回収には冪等なdropコールバックを指定する。
- 通常のNativeセッションで `ALTER SESSION SET INTEGER_MODE = 'NUMBER38'` を指定するとSELECT・VIEW・CTASの明示的な整数別名へのCAST、TRY_CAST、二重コロン変換をNUMBER(38,0)として扱う。既定はLONG。通常の整数列定義は64ビットのまま。世代指定とINTEGER_MODEは独自拡張。

## 段階7-04 開発版

- [実装範囲と検証手順](../measurements/stage-7-04.md)。単一NativeのNode Edgeで、専用台帳を設定した通常セッションから `USE GENERATION LATEST`、番号指定、`UNSET GENERATION` を使用できる。対象はGD.SのFACT・SUMMARY。セッション終了前の明示解除が必要。
- TO_NUMBER、TO_NUMERIC、TO_DECIMALと各TRY版について、VIEWの列型に既定のNUMBER(38,0)とリテラル指定の精度・小数桁数を反映する。整数別名の64ビット制限は継続。38桁にはNUMBERを使う。
- 公開競合時に勝者の世代から候補を再構築し、台帳登録した未公開候補を回収できる。Supersetは統合コード経由で参照中の世代を保護する。

## 段階7-03 開発版

- [ローカルの公開セッション](../measurements/stage-7-03.md)は `USE GENERATION LATEST` または番号でGD.SのFACTとSUMMARYを固定し、`UNSET GENERATION` で解除する。Pythonの実験用SQLインターフェースで、NativeサーバーやSnowflakeのSQL構文としては提供しない。7-02のMART_DONEとは別台帳。
- [Snowflakeの整数別名](https://docs.snowflake.com/en/sql-reference/data-types-numeric)を参考に、幅を省略したBYTEINT、TINYINT、SMALLINT、INT、INTEGERのキャストをBIGINTと同じ符号付き64ビットに統一。7-02でのBYTEINTの8ビット制約を変更した。従来オーバーフローした値が成功し、Arrow返却型も変わる。38桁整数は明示的なNUMBER(38,0)を使う。

## 段階7-02 開発版

- 単一Nativeで公開済みの複数表を `mart_reader.pin(c, generation=番号, tables=表名タプル)` で一括指定できる。単一公開者、初期化済みの世代0、連続した台帳、公開後に変更しないCLONE群を前提とする。セッション全体の履歴参照には適用しない。
- 整数のROUNDをNUMBER(38,0)で計算する。整数桁指定の対応範囲は−38〜38。丸めでBIGINT上限を越える場合も固定小数点で返す。従来の浮動小数点を前提にするクライアントは返却型の変更に注意。詳細は[検証記録](../measurements/stage-7-02.md)。

## 段階7-01 開発版

preview.3 公開後の変更。対象は単一 Native。詳細は[実装・検証記録](../measurements/stage-7-01.md)。

- 直接列を使う外部結合では相手のない側をNULL許容にする。FULL OUTERでは両側が対象。結合前のNOT NULL制約は変更しない。
- [ROUND](https://docs.snowflake.com/en/sql-reference/functions/round) の動的な整数桁指定では入力の小数桁数を保持する。NUMBER(p,s) に対する結果はNUMBER(38,s)。指定範囲はローカル実装の−38〜38。Snowflakeの全範囲は対象外。
- セッションの現地時刻が重複する場合、オフセット指定がなければ先の瞬間を選ぶ。明示したオフセットは優先する。欠落時刻はTO_TIMESTAMP_LTZでエラー、TRY_TO_TIMESTAMP_LTZでNULL。Iceberg保存では時点を保持し、LTZの表示はセッションに従う。夏時間の規則はローカル仕様で、Snowflake実機との比較は未実施。

## 段階6の開発版

[第25次と導入結果](../measurements/stage-6-06.md)。既存640式に21式を追加。Nativeでは数値4引数の [HAVERSINE](https://docs.snowflake.com/en/sql-reference/functions/haversine) を緯度、経度、緯度、経度の順で指定する。単位は度、戻り値はkm単位のDOUBLE。いずれかがNULLならNULL。VIEWとCTASでも利用できる。座標範囲外や非数値の暗黙変換は保証しない。

[Dynamic Tables](../measurements/stage-6-04.md)は限定した複合キー、AVG、COUNT DISTINCT、LEFT JOINに対応。[更新方式](../measurements/stage-6-05.md)は出力行数と変更キー数を用いた判断で、最小コストの保証はない。Workbenchの診断とリネージュは単一Nativeの開発機能。

開発版の単一 Native は、通常の SELECT の `PROFILE` に独自の [edge 区間計測](../measurements/stage-6-01.md) を追加する。エンジン実行と結果キャッシュ命中を区別し、未計測時は省略する。静的計画には含めない。

## 段階5の互換範囲（ac10e6c）

以下は単一 Native で確認した範囲。過去の記述と異なる場合はこちらを優先する。

- [第24次](../measurements/stage-5-02.md)までの612式はローカル期待値で確認。ROUND のモードは固定小数・定数桁指定・リテラルに限定。NYの夏時間の欠落時刻はエラー、重複時刻は先の瞬間を採用。Snowflake実機との同値性は未確認。
- [Dynamic Tables](../measurements/stage-5-03.md) は単一キー、COUNT(*) と SUM・MIN・MAX、引用列別名、定型の2親内部結合に対応。初回CTAS後に変更キーでMERGEする。SHOWの方針列と直近実績は区別し、実績はTASK_HISTORYを参照。dbt月次処理の1%閾値は別機能。
- [公開世代](../measurements/stage-5-01.md) は専用読取りで明細と集計の組を固定する。任意の複数SELECTや任意のBI画面の一括確定は保証しない。
- [Stream](../measurements/stage-5-05.md) は条件を満たす更新に位置情報を利用。4,096世代を超えると変更ファイルの両端を比較する。復元経路の違いで差分の意味は変えない。
