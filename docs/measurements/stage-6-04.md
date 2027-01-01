# 6-04　Dynamic Tables の集計・更新判断と復旧

対象はローカルの単一Native EdgeとSQLエンジン。段階3EのCloudflare実環境と00a正式採取は対象外。

## 使い方

```sql
CREATE DYNAMIC TABLE GD.S.FACT TARGET_LAG='1 MINUTE' WAREHOUSE=WH REFRESH_MODE=AUTO AS
SELECT sold_month, category, COUNT(*) AS n, SUM(units) AS total,
       AVG(units) AS mean_units, COUNT(DISTINCT units) AS kinds
FROM GD.S.MART_SALES GROUP BY sold_month, category;
ALTER DYNAMIC TABLE GD.S.FACT SUSPEND;
ALTER DYNAMIC TABLE GD.S.FACT RESUME;
SHOW DYNAMIC TABLES;
```

- 先頭1〜4列のキー、必須の COUNT(*) と1個以上の集計。キーは SELECT、ON、GROUP BY の順序を一致させる。2入力は A、B の同名キーによる等値 INNER / LEFT JOIN。集計引数は単一列か A列とB列の和・差。通常の等値JOINではNULL同士は結合しない。グループの差分照合はNULL同士を同一キーとして扱う。
- 初回はCTAS。従来の定義は変更キーのみをMERGEする。AUTOは更新ごとに両親のStreamから旧・新キーを重複排除し、1件以上かつ現在の出力行数の半数以上なら出力と左入力の全キーも含めて再構成する。集計が消失したキーは削除。判定と反映を1つのMERGEに収める。空の出力に変更が届いた場合も全件が対象となる。
- 50%は実験用の固定閾値。変更キーが少なくても集計側に原表全走査が残る。SHOW の REFRESH_POLICY と POLICY_REASON は設定方針であり、個別実行の実績は示さない。更新状態は TASK_HISTORY も確認する。
- 2親のいずれかに未反映の原表変更がある間は子の実行を見送る。停止中の親に変更がなければ子は更新可能。停止は進行中の確定を取り消さない。停止前後の読取りは子マート単体で確認する。
- 6-03の `quality_report.dynamic_nodes` に SHOW の行、生成順の完全修飾名からタスクIDと作成Query IDへの対応、入力列の完全な一覧を渡す。`run_checks` の結果をWorkbenchで開く。COUNT(*) の行依存は当該入力の全宣言列に保守的に展開する。単純な大文字名が対象。品質検査は公開後のPython処理で、各スケジュール実行を拒否する制約ではない。生成履歴と直近の更新SQLは区別する。

## 検証手順

ローカルの既存Native releaseビルドとQuickstart依存環境で行う。

```bash
pnpm --dir apps/edge build:node
export LH_RELEASE=1 SHIROKUMA_SESSION_TX=1 QUICKSTART_LOCKED=1
uv run --no-project --isolated --python 3.11.14 --with-requirements samples/quickstart/locks/dbt.txt \
  --with ./clients/python --with-editable ./clients/dbt-adapter --with ./clients/bi --with SQLAlchemy==1.4.54 \
  bash scripts/stage3f-native.sh --isolated --6-dynamic 10000000
```

[隔離試験](../../scripts/stage6_dynamic.py)は原表20ファイルの120グループと返品表を使用する。開発用に1分を1秒に短縮。両親の反映後、子の再開前にEdgeとSQLエンジンをSIGKILLし、同じ永続状態から再起動する。再開前の旧版を確認し、明示RESUME後に全行全列と4本のStreamの消費状況を確認する。

## 結果と限界

最終修正後の1,000万行試験。取込み24.130秒。初回、再起動後、90キー更新、返品の遅着、NULLキーの追加、削除の6時点で、同一の原表状態から再計算した親2表と子の全行・全列が一致。子はNULLキー追加時121行、ほか120行。4本のStreamはいずれも消費済み。数量平均と重複除外件数を含む。LEFT JOIN未成立の返品額NULLは品質検査で119行を検出した。意図した未成立であり不具合ではない。

|測定対象|秒|
|---|---:|
|1/120キー更新、FACT再開から反映確認まで|2.118|
|90/120キー更新、FACT再開から反映確認まで|2.908|
|原表からの子の再計算SELECT、6時点の最小〜最大|0.234〜0.270|

更新は各1回の観測でスケジュール待ち、確定、ポーリングを含む。SELECTは書込みを含まないため速さを直接比較できない。増分の方が高速という結論は出さない。10Mの変更はそれぞれ1行と90行。変更率の分母は1,000万行ではなく120グループ。

動作経路は専用の使い捨て表で検証した。出力5グループ中1グループを意図的に削除し、残り4グループ中1キーの変更で欠落はそのまま、2キーの変更で欠落が復元された。下流のStreamには再構成の対象全体ではなく、実際の差分が出る。売上の試験では1キーと90キーを確認した。

## 独立レビュー対応

初回の2件を受け、単一親の新規子モデルも独自のスケジュールと祖先の未消費判定を使うように修正。子の停止中に親が処理を終えても、追加書込みなしで再開後に追いつくことを実測した。既存の AFTER 方式のタスクは自動変換しないため、適用にはモデルの再作成が必要。第2の指摘はTask IDの一致、旧メタデータ、キー数上限、リネージュの異常入力、方式切替の境界試験を追加した。全件再構成の判定に下流120キーを要求する提案は、実測した正味差分の性質から上記の欠落復元試験に置き換えた。

Edgeの関連22件、Web 102件、Python品質6件、型検査とRuffに合格。対象外は任意のSQL構文木、任意の読取りでの世代指定、複数表に対する独立したSELECTの原子的な時点固定、コミット途中の強制終了。今回の停止点は親確定後・子再開前。品質レポートは6-03の上限を引き継ぎ、COUNT(*) 展開後の入力は1列につき32列まで。

Antigravity（Gemini 4 Neon xHigh）の再レビューは APPROVE。前提の1,000万行試験と既存の --5-dynamic に合格した。軽微な指摘2件にも対応し、同一IDの重複行拒否と単一親の初期作成拒否・定期実行・未消費判定を単体試験で直接確認した。

**判定**　単一Nativeの今回の開発範囲で6-04完了。6-05のIceberg性能検証へ移行可。AUTOの追加走査・書換えコストは引き続き測定対象とする。00aは明示承認まで保留、段階3Eは凍結継続。
