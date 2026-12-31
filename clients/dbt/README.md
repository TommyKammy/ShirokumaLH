# ローカルの売上マートとdbt Core

新規のローカル Quickstart は [専用 dbt アダプター](../dbt-adapter/README.md) を使用します。以下は段階3で使用したブリッジの再現手順です。

Python 3.11、ローカルカタログ、ビルド済みのネイティブサーバー・Node版Edgeを使う。リポジトリ直下で実行する。

```sh
uv venv --python 3.11 /tmp/lh-dbt-env
uv pip install --python /tmp/lh-dbt-env/bin/python -r clients/dbt/requirements.txt
export PATH="/tmp/lh-dbt-env/bin:$PATH"
LH_DBT_ARTIFACTS="$(mktemp -d)/sales" bash scripts/stage3f-native.sh --dbt
```

指定先は新規ディレクトリに限る。省略時は一時保存して終了時に削除する。テスト用DBとウェアハウスは終了時に削除される。実行結果やログはローカルに保持する。

## 対応範囲

専用プロセスの中でdbt-duckdbのアダプターを拡張する。DuckDBはdbt内部の管理を担当する。付属のマテリアライゼーションと品質検査が生成する `/*lh*/` 付きSQLは既存PythonクライアントでループバックのShirokumaLHに送る。実行主体はローカル試験用のセッション。通常の `dbt run` だけではこの拡張は読み込まれない。汎用ドライバー、dbt seed、カタログ同期、任意のdbtプロジェクトは対象外。

- 売上と返品をPythonで用意し、初回はCTAS、以後は入力全体を再集計してキー単位にMERGEする。売上1件につき返品は最大1件。入力から消えた行の自動削除や差分抽出は行わない。
- 候補表のキー重複、NULL・負額、元表との金額・行の一致をdbt testで検査する。3件の合格を確認してから公開表を作成・更新する。単一の実行者を想定し、検査中の別書込みや複数文の原子性は保証しない。
- 各実行の manifest.json と run_results.json の実行IDを照合する。lineage.json は親ノード、クエリID、モデルのコンパイル済みSELECTから求めた値の列依存を保持する。対象は明示的な列を持つ付属モデルで、結合条件による行の選択や一般的なSQLの全依存は含まない。
- good、reject、accept の publication.json は検査対象のモデル実行、検査実行、公開先、判定、成功時の公開クエリを記録する。Icebergの物理スナップショット単位の系譜は未対応。

## 複数モデルと差分公開

`--dbt-flow` は別のdbtプロジェクト `mart/` を使う。Superset 6.1.0とdbtで必要なsqlglotの版が異なるため、上のdbt用環境と別にBI用環境を用意する。ネイティブサーバー、Edge、ローカル依存イメージを準備したリポジトリ直下で実行する。

```sh
uv venv --python 3.11 /tmp/lh-bi-env
uv pip install --python /tmp/lh-bi-env/bin/python ./clients/bi apache-superset==6.1.0
out=$(mktemp -d)
PATH="/tmp/lh-bi-env/bin:$PATH" LH_DBT_PYTHON=/tmp/lh-dbt-env/bin/python \
SHIROKUMA_DECODED_CACHE_MIB=1024 bash scripts/stage3f-native.sh --isolated --dbt-flow "$out/run"
```

既定は1,000万行。予行は `LH_FLOW_ROWS=200000`。出力先は毎回新規にする。seedで分類コードを登録し、delta_monthsで変更通知の区間（下限を除き上限を含む）から重複しない月・分類を選ぶ。monthlyでは件数ゼロを削除、変更分を更新、新規分を追加する。同じ区間の再適用は変更ゼロを要求する。初回は全キー、増分は初回公開時に作った標準Streamの更新前後の月・分類を重複排除してchanged_groupsに登録する。移動した行の新旧キーを両方取り込み、合計が相殺される場合も再計算する。TABLE_SNAPSHOTSの最新クエリIDで処理中の変更を確認する。分類マスターは固定。2増分を実行する。INSERT INTO changed_groups SELECT DISTINCT ... FROM sales_delta により変更キーの保存とStreamの消費をまとめ、各回の未消費件数が0であることを検査する。公開進捗とStream消費は別で、dbt再適用には保存したキーを使う。履歴比較方式はstage3f_history.extractのstream=Falseで利用できる。

公開前に分類コードとキーの一意性、元データとの全件照合をdbt testで検査する。公開は単一のINSERT OVERWRITE。対象表の読取りは文ごとのスナップショットで、複数文のBEGIN・ROLLBACKは提供しない。書込みと検査の間に別の処理が候補を変更しないことが前提。初回の表作成は別処理。差分公開の前に操作IDとモデル・検査の実行IDを保存し、初回増分の公開後の記録直前に専用PythonワーカーをSIGKILLで停止する。親が新規プロセスを起動し、同じ操作ID・種別・確定状態を照合して公開済みの履歴位置を更新する。再開は同じローカル環境・同じ台帳で行い、確定を証明できなければ進捗を更新せず停止する。送信直前に停止して履歴が存在しない場合も自動再送しない。試験終了後は環境を破棄するので、出力先だけで別環境に再開はできない。

各実行のlineage.jsonに直近の入力列と同一実行内で辿った入力元（origins）、checkpoint.jsonに公開済み区間、timings.jsonに秒単位の時間と行数を保存する。BIは保存チャートのAPI応答までを計測する。

月次表の更新は単一書込みを前提に、monthly_transactionで公開表から作業表を初期化して行う。公開意図の記録前に例外または未確定でスコープを抜けると作業表を元に戻す。記録後は復旧を優先し、未解決の間は次の作業を拒否する。元データ、変更キー、中間モデルは巻き戻さない。初回作成とサーバーの再起動は復旧試験の対象外。

dbt増分実行から公開ワーカーの再起動まで、読取専用Python接続とSupersetの2アカウントが同じ公開表を繰り返し読む。各応答は旧版または新版に一致し、新版を見た後は旧版に戻らないことを検査する。Superset側は同一の読取専用接続を共有する。timings.jsonのpython・admin・analyst2には版別の観測数と最大応答秒数を記録する。

複合障害試験は上記コマンドの `--isolated --dbt-flow` を `--isolated --lost-commit --dbt-flow` に置き換える。2回目の変更キー保存時、隔離カタログへのプロキシが成功応答を1回だけ遮断する。同じ操作ID・同じSQLを再提出し、1グループの反映を確認する。出力のsecond_readersは2回目の参照結果。親プロセスごと停止した場合の自動再開は対象外。

### ローカルの並行更新と再開試験

上記の隔離環境・dbtとBI用のPythonを準備し、出力先に未作成のディレクトリを指定する。

```sh
SHIROKUMA_SESSION_TX=1 bash scripts/stage3f-native.sh --isolated --lost-commit --dbt-flow /tmp/lh-dbt-new
```

既定1,000万件。20万件以上で2セッションが別のIDを予約し、未確定中にdbt testを実行後、同時にCOMMITを要求する。1回目にID 23へ+1、2回目に一方が23と60023へ+1、他方が120023へ−1。3行の最終値と同じ月・分類への純増1を別々に照合する。PythonとSupersetの参照先は公開済みのreleased。元表で2つのCOMMITが同時に可視化される保証はない。

専用ディレクトリのextract2.jsonとextract3.jsonは各回の前後のスナップショットを指す文ID、連番と操作IDを送信前に保存する。第2増分で応答喪失後に抽出プロセスを停止し、同じ操作IDで再開する。Stream残件0を確認して件数を追記する。抽出中は元表を固定し、抽出者は1つに限る。境界が変われば停止する。試験全体の途中再起動には対応しない。

## 3M-03 月次台帳の読取りと更新

`monthly.py` は単一書込みジョブ専用。初期集計の直後に原表の専用Streamを作成し、原表の変更と台帳更新を直列化する。結果キャッシュは無効にする。月はこの検証モデルの整数キー。

```python
# 売上の確定件数から変更前後のイメージ数を見積もる
images = inserted + deleted + 2 * updated
mode = monthly.refresh(cur, initial_rows, build, images=images)
source, rows = monthly.read(cur, start=2, stop=9, by_sku=True, counts=True)
```

`build` は [実行例](../../scripts/stage3l_mart.py) のdbt呼出し。見積もりは更新方式だけに使う。未消費変更の判定を省略せず、件数が不明でも更新を落とさない。更新成功後は見積もりをリセットする。`read` は期間の下限を含み上限を除く。商品を1つに限定する場合は `sku` を指定する。`counts=True` では行数と金額がNULLでない件数も返す。未消費の変更があれば原表から再集計する。

## 単一MERGEの再開

ローカルの専用モデルで、次の環境変数を同時に設定する。

- `LH_DBT_MERGE_JOURNAL` はモデル専用の永続SQLiteファイル。コンパイル済みSQLを含むため非公開の場所に置く。
- `LH_DBT_SCOPE` は接続主体、データベース、スキーマ、モデルを区別する固定名。
- `LH_DBT_JOB` は増分実行ごとの一意なキー。中断後の再実行では同じキーを使う。

対象は既存ブリッジの `/*lh*/` に続く単一の `MERGE INTO ` 文。fetch と LH_DBT_OPERATION の指定は併用不可。実行中は他のモデルや別のStream消費者を動かさない。同一ジョブのSQL変更と未完了ジョブの追越しを拒否する。確定済みの再実行は影響行数0で終了。結果不明の場合は次回同じ操作IDで再開し、確定競合の場合のみ新IDで1回再試行する。dbtプロセス自体の再起動は呼出し側で行う。複数モデルの一括再開、入力のスナップショット固定、任意のdbtマクロには対応しない。

### Recovering a rejected local MERGE

Keep one private SQLite journal per model and execution context. A first-send
`OBJECT_NOT_FOUND`, `INVALID_PARAMETER_VALUE` or `SYNTAX_ERROR` stops later jobs.
To correct it, run the same job with the corrected model and set
`LH_DBT_REPLACE_REJECTED` to the **exact previous compiled statement** for
that invocation only. Unset it before normal replay. The Python equivalent is
`apply_merge(cursor, new_sql, path, job, scope, replace_rejected=old_sql)`.
To abandon that rejected job explicitly, use
`discard_rejected(cursor, path, job, scope, old_sql)` from `merge_journal`.
Discard removes its local identity. Avoid reusing the job ID.
Neither operation clears ambiguous or expired results, including old journals
without a rejection record. Preserve these for reconciliation.
