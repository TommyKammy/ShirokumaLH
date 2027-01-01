# Snowflake互換仕様の追補

[基準仕様](snowflake-compat.md)に対する追加分。記述が異なる場合は新しい段階を優先する。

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
