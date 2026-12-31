# 段階4-05　長期履歴と増分更新

単一のローカル Native で検証した。比較元は 8afd673。段階3E、00a正式採取、外部サービスでの本番検証は対象外。

## Stream と複数モデル

- [Stream](../../crates/engine/src/stream.rs) は変更位置を追う上限を64から4,096世代に拡張した。位置情報は1世代64 KiB、合計4 MiBまで。128ファイル組と統合後512区間の制限は維持する。上限を超えたり位置対応を証明できない場合は始点と終点の比較に戻る。履歴自体が失効した場合の復元は対象外。
- [混合履歴](../../scripts/stage4_history.py) では4行中1行を70回更新。ログで70世代を1ファイル・1位置に統合したことを確認し、取得は初回約89 ms、境界試験追加後の再実行で約83 msだった。削除、過去期間への挿入、途中のCOMPACT、元の値への戻しの後、削除と遅着だけが残った。別表への消費結果と残件ゼロを照合した。4,096世代の実測はしていない。
- [Dynamic Tables](../../apps/edge/src/node/dynamic.ts) で単一表の COUNT(*) と組み合わせる関数に MIN、MAX を追加。列名は LINES、NET に限定。2親の子は引き続き内部結合と加減算の SUM に限定する。[連鎖試験](../../scripts/stage3m_chain.py) では売上親を更新し返金親を停止、古い親の組合せによる新規作成を拒否し、既存の子を旧版に保つ。両親の確定後、子の更新を止めたまま Edge とエンジンを強制停止して復旧する。SUM、MIN、MAXの各試験で子の全行を照合した。MINとMAXは極値の削除と全件NULLも照合した。親を個別に読む利用者への全表一括公開や、ポーリング間の不可視性までは保証しない。

## 合成売上1,000万件

[月次ジョブ](../../clients/dbt/monthly.py) は単一書込み元の確定行数から INSERT と DELETE に応じて母数を補正し、UPDATE は変更前後の2件として計上する。変更イメージが現在行数の1%以上で全再構築、未満で増分、Streamが空なら再利用する。失敗時は推定値を保持する。推定値はプロセス内だけで使い、消費済みかどうかは永続Streamで判断する。反復更新は過大推定し得る。固定1%が最速との結論は出していない。

[dbt検証](../../scripts/stage3l_mart.py) は既存の検証用アダプターを使用。5回とも別表への全再構築と190グループ全列が一致し、再実行はすべて再利用。時間は方式選択と更新・検査を含み、別表との比較時間は含まない。

|変更イメージ数|選択|秒|
|---:|---|---:|
|2,000,000|全再構築|1.917|
|4|増分|0.606|
|2|増分|1.085|
|100,000|全再構築|1.048|
|1,000,000|全再構築|1.256|

確定後にエンジンを強制停止し、台帳と原表の各経路で別々に再起動した。未消費差分はなく、キャッシュ無効で各5回の月次結果が停止前と一致した。中央値は台帳41.0 ms、原表246.1 ms。確定途中の停止や再送ではない。

## NYC TLC 1,000万件

[4-04](stage-4-04.md) と同一の4クエリを実行。DuckDB と毎回照合した。結果キャッシュ無効、初回を除く3回の中央値をミリ秒で示す。

|SQL|4-04最終|4-05|
|---|---:|---:|
|区分別集計|87.7|83.6|
|範囲検索|41.2|41.6|
|COUNT DISTINCT|81.8|81.9|
|DECIMAL合計|78.9|81.8|

最大の増加は DECIMAL 合計で約3.7%。短い試行であり、他のビルド負荷の影響も除外できない。4-06でも追跡する。

## 再現

リポジトリ直下で make demo-build を実行し、ローカルの隔離環境を使用する。

```sh
export LH_RELEASE=1
native405() {
  uv run --no-project --python 3.11 --with pyarrow==27.0.0 bash scripts/stage3f-native.sh --isolated "$@"
}
native405 --4-history
SHIROKUMA_SESSION_TX=1 native405 --3m-chain peak
SHIROKUMA_SESSION_TX=1 native405 --3m-chain floor
SHIROKUMA_SESSION_TX=1 native405 --3m-chain
LH_AUTO=1 LH_DELTA_COST=1 LH_HARD_RESTART=1 LH_FLOW_ROWS=10000000 uv run --no-project --python 3.11 --with-requirements clients/dbt/requirements.txt bash scripts/stage3f-native.sh --isolated --3l-mart
uv run --no-project --python 3.11 --with duckdb==1.4.3 --with pyarrow==27.0.0 --with 'pyiceberg[pyarrow]==0.12.0' bash scripts/stage3f-native.sh --isolated --4-sql perf
```

## 判定

単一Nativeの検証範囲で合格。RustのengineライブラリとStream試験で271件合格、1件除外。Python 131件、EdgeのDynamic Tables 4件、第20〜23次SQL 93式が合格。Antigravity（Gemini 4 Neon xHigh）の初回指摘は推定変更数ゼロ時の未消費見落としだった。既存の実装が必ずStreamを確認することを再確認し、空・未消費の回帰試験を追加した。独立再レビューで承認。次の4-06ではSuperset経由の同時利用を確認する。
