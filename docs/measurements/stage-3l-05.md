# 3L-05　月次集計の再利用と段階3Lの判定

**個人開発の単一Nativeで3Lを条件付き完了とする。** 3Mに進める。読み取りと更新の正確性、障害再送は限定した構成で確認できた。変更量から最速の更新方式を予測する課題は残る。00a正式採取、3E、Cloudflare本番・課金は対象外。

## 更新方式と無効化

[monthly.py](../../clients/dbt/monthly.py) は [dbtジョブ](../../scripts/stage3l_mart.py) 専用。初期集計後に専用の標準Streamを作り、更新ジョブだけがこれを消費する。原表の書込みと更新を直列化し、台帳への直接変更を行わず、結果キャッシュを無効にする前提である。

- 未消費の変更イメージが0件ならdbtを起動しない。基準行数の1%未満なら符号付き増分を加算し、1%以上なら原表から全グループを再計算する。基準は初期行数。UPDATEは通常2イメージ。1%は[前回](stage-3l-04.md)の比較から置いた暫定値。
- 全再集計は原表の値とStreamの変更キーを同じMERGEに含める。消えたグループを削除してオフセットも確定する。既存台帳が壊れた場合の修復は対象外。
- 月次読取りはStreamの変更有無を台帳参照の前後に確認する。変更があれば原表へ切り替える。任意SQLの自動書換えや汎用の結果キャッシュではない。

1,000万行で期間削除、NULLへの移動、返品、金額訂正、以下の変更を順次実行した。各回で台帳の全190集計行を独立CTASと照合し、最終的に月別合計を原表と比較。単位は秒、各条件1回。

| 更新行数 | Stream行数 | 自動選択 | 判定と更新 | 比較用の別表CTAS |
|---:|---:|---|---:|---:|
| 1 | 2 | 増分 | 1.008 | 0.674 |
| 50,000 | 100,000 | 全再集計 | 1.222 | 0.709 |
| 500,000 | 1,000,000 | 全再集計 | 1.703 | 0.752 |

再実行時の変更なし判定は15.5〜17.2ms。別表CTASにはオフセット確定や既存表の公開処理が含まれない。自動経路ではCOUNTとMERGEで差分を二度計算するため、更新時間の優位性は確認できていない。次は変更量推定の低コスト化と、同じ公開条件で増分・全再集計を比較する。

## BI読取り

同一の月次合計をPython DB-APIから各5回取得。経路ごとにSQLエンジンを再起動し、プロセスのRSSを約20ms間隔で採取した。初回を含む中央値で比較する。Edgeやストレージのキャッシュは維持し、他の試験と一部並走した。測定間の瞬間ピークは捕捉できない。

| 経路 | 初回ms | 中央値ms | 観測最大RSS MiB | 開始時からの増分MiB |
|---|---:|---:|---:|---:|
| 原表 | 123.5 | 123.5 | 59.6 | 42.9 |
| 月次台帳と無効化確認 | 35.7 | 32.6 | 55.8 | 28.4 |

別の1,000万行試験でSuperset 2利用者が各24回参照し、各13回がdbt増分とDynamic Table更新の両方に重なった。最大応答はいずれも104ms。これは既存の自動更新経路の回帰試験であり、上表の月次ルーティングはSupersetに組み込んでいない。

## 第十九次SQL Gap

整数の [BIT_AND](https://docs.snowflake.com/en/sql-reference/functions/bitand)、[BIT_OR](https://docs.snowflake.com/en/sql-reference/functions/bitor)、[BIT_XOR](https://docs.snowflake.com/en/sql-reference/functions/bitxor)、[BIT_NOT](https://docs.snowflake.com/en/sql-reference/functions/bitnot) 別名を既存実装に接続した。変更前0/17。初回修正後は数値が一致しても期待型をintとしたため13式が不一致。NUMBER(38,0)のDB-API型をDecimalとする既存契約に合わせ、全セルの型を照合して17/17。既存440式も一致。BINARYやパディングを含めた網羅率、Snowflake実機との一致率は未測定。

## 段階判定と残る差

| 項目 | 到達範囲 | 次の優先課題 |
|---|---|---|
| [01](stage-3l-01.md)・[02](stage-3l-02.md) | Stream、Task MERGE、差分復元、更新再開 | P1　差分の二重計算をなくし、疎な変更で再測定 |
| [03](stage-3l-03.md)・[04](stage-3l-04.md) | Nativeの単一親連鎖、決済検査、列依存、4表公開とオフセット再送 | P1　複数親JOINの更新整合性、直接Iceberg参照との可視性差 |
| 05 | 専用ジョブの自動選択、月次合計の再利用、整数別名 | P1　実際のBI生成SQLで型・NULL・診断・計画選択を比較 |
| 横断 | 特定の集計定義と業務入力に限定 | P2　汎用の列追跡、品質検査、再帰FLATTEN、第三者向け再現手順 |

[SnowflakeのDynamic Tables](https://docs.snowflake.com/en/user-guide/dynamic-tables/overview) と比べ、複雑な依存グラフの推論や目標遅延に応じた更新管理は限定的。3Mは実クライアントで観測可能な型・診断の改善を先行し、3Nでは固定サンプルで再現性を検証する。

## 再現方法

[03の環境](stage-3l-03.md)でreleaseとWasm、Edgeをビルドする。以下は個別の使い捨てNative環境で実行する。

```bash
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 LH_STORE_TMPFS=1 LH_STORE_TMPFS_GIB=6
export LH_LOW_RSS=1 SHIROKUMA_TARGET_PARTITIONS=4
LH_AUTO=1 LH_DELTA_COST=1 bash scripts/stage3f-native.sh --isolated --3l-mart
LH_AUTO=1 LH_NULL_SKU=1 LH_FLOW_ROWS=2000 bash scripts/stage3f-native.sh --isolated --3l-mart
bash scripts/stage3f-native.sh --isolated --compat78 "$(mktemp -d)/gap.json"
# LH_BI_PYTHONにSuperset環境のPythonを指定
bash scripts/stage3f-native.sh --isolated --3l-live
python3 -B -m unittest scripts.test_stage3l_monthly
```

## 回帰と独立レビュー

Engine互換関数38件、SQLライブラリ24件、Pythonの分岐・無効化4件が成功。Clippy、Rust整形、変更した月次処理と第十九次試験のRuff確認も成功。独立レビューの3件を反映し、再レビューで重大な残件なし。標準のSKUはNOT NULLだが、NULL許容時の重複を避ける比較を追加した。別途2,000行で期間とSKUがともにNULLの行を挿入、訂正、削除し、各回で独立CTASと一致した。ほかに分岐そのものの期待値照合とRSS測定前のエンジン再起動を追加した。
