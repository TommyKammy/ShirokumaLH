# 5-03　Dynamic Tables の複数集計と更新判断

## Native での利用例

```sql
CREATE DYNAMIC TABLE GD.S.GROSS TARGET_LAG='1 MINUTE' WAREHOUSE=WH AS
SELECT category, COUNT(*) AS "Row Count", SUM("Unit Price") AS "Total",
       MIN("Unit Price") AS floor_price, MAX("Unit Price") AS peak
FROM GD.S.ORDERS GROUP BY category;
SHOW DYNAMIC TABLES;
```

[Native の定義解析](../../apps/edge/src/node/dynamic.ts)は先頭のグループキー1列、COUNT(*)、1個以上の SUM・MIN・MAX を受け付ける。COUNT はグループ消失と値が全件 NULL の場合を区別する。2親は A と B の同名キーの内部結合で、集計対象は両側の列の和または差とする。列・集計別名は二重引用符で大文字小文字と空白を保持できる。表は引き続き3部名、オブジェクトと倉庫は単純な大文字名に解決できるものに限定する。AVG、任意の式、一般的な JOIN には未対応。

SHOW の INITIAL_MODE は初回の FULL（CTAS）、REFRESH_POLICY は以降の INCREMENTAL（MERGE）。POLICY_REASON は単一入力の変更キーの重複排除または2入力の変更キーの和集合を示す。集計側の全表走査削減や直近の更新成功を表す値ではない。実行結果は TASK_HISTORY を確認する。SOURCE_TABLE と COLUMN_LINEAGE は末尾2列。リネージュは集計入力とグループキーへの直接依存を返す。

## 更新判断と再現手順

変更量に応じた自動選択は[月次 dbt ジョブ](../../clients/dbt/monthly.py)の機能。AUTO_DECISION の JSON は実行前の判断で、成功後に AUTO が出る。単一書込み元の変更イメージ数（UPDATE は前後2件）を使う。Stream が空なら再利用、変更ありで推定値なし・ゼロなら1件と仮定する。判定の分母は最低1行。しきい値は1%を切り上げた件数。推定が外れても消費対象は固定された Stream 区間である。

Quickstart のビルド後、リポジトリ直下で実行する。各試験は使い捨ての Native 環境を作る。復旧試験はその環境のプロセスを強制停止する。

```bash
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 QUICKSTART_LOCKED=1
uv run --no-project --python 3.11 --with-requirements clients/dbt/requirements.txt \
  bash scripts/stage3f-native.sh --isolated --5-dynamic
LH_AUTO=1 LH_DELTA_COST=1 LH_HARD_RESTART=1 LH_FLOW_ROWS=10000000 \
  uv run --no-project --python 3.11 --with-requirements clients/dbt/requirements.txt \
  bash scripts/stage3f-native.sh --isolated --3l-mart
```

## 2親モデルと障害復旧

[小規模の実データベース試験](../../scripts/stage5_dynamic.py)では注文・返金それぞれの集計と子の差引マートを原表から再計算した。初回、復旧後、返金再挿入、返金額 NULL、注文削除の5時点で全行全列が一致し、4本の Stream に残件がないことを確認した。片親の停止中は子の旧版を確認。両親確定・子停止中に Edge と SQL エンジンを SIGKILL し、再起動後に子を再開した。自動再開、確定処理の途中での停止、独立した親への同時 SELECT の原子性は判定外。

## 月次 dbt の実測

別試験として [検証用 dbt アダプター](../../scripts/stage3l_mart.py)で2万件と1,000万件を確認した。以下は1,000万件の実行順。選択から更新までの単発値で、比較用の全再構築時間を含まない。

| 変更イメージ数 | 判断 | 秒 |
|---:|---|---:|
| 2,000,000 | 全再構築 | 1.984 |
| 4 | 増分 | 0.636 |
| 2 | 増分 | 0.632 |
| 100,000 | 全再構築 | 1.066 |
| 1,000,000 | 全再構築 | 1.284 |

各回とも別表への全再構築と全行一致。直後の再実行は5回とも再利用。各経路の前に SQL エンジンを強制再起動し、Python の月次読取り5回の中央値は事前集計 41.3 ms、原表 238.6 ms。1%が最適という評価や Superset 画面の計測はしていない。

## 独立レビューと判定

Antigravity（Gemini 4 Neon xHigh）の初回判定は e615bde に対して REQUEST_CHANGES。5件中3件を採用した。

- 特殊な引用別名でリネージュが消えるため、辞書にプロトタイプを持たせないようにした。
- RESUME 失敗時に Task ID で登録を取り消す。HTTP エラーと例外の両方を試験した。
- 引用の有無で同じ大文字キーを一致させ、秒単位の上限を86,400秒まで確認した。
- 旧版 cc6e922 に lineage 列がないという指摘は旧コードの定義と異なるため不採用。INSERT は列名を明示した。
- 負の推定値で再利用されるという指摘は既存の strategy が ValueError を返すため不採用。回帰試験を追加した。

**82f80b9 の独立再レビューは APPROVE。単一 Native の対象範囲で5-03完了、5-04に進める。** Edge 712件成功・4件スキップ、月次処理10件成功。従来の SUM・MIN・MAX の連鎖と単一親を確認。修正版で引用キーと二重引用符を含む別名を使い、2親モデルの5時点を再照合した。月次の実測は e615bde で取得し、その後月次処理の実装変更はない。

初回の親状態確認と CTAS は別文なので、作成と同時の親更新は保証しない。5-04では4,096世代前後の履歴と位置情報上限を分けて測定する。00a 正式採取は承認待ち、段階3E は凍結を継続する。
