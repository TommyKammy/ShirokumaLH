# 3N-06　予約の可視化と再編成を含む差分の復元

対象は個人開発向けの隔離Native環境。[3N-01のNYC TLC原本](stage-3n-01.md)と[3N-02の投影](stage-3n-02.md)を使用。連番id、乗車年月、支払区分、セント換算額、内部行IDを比較する。金額の変更は合成で、TLCが配布した訂正履歴ではない。00a正式採取は承認待ち、3Eは凍結。

## 再現

[3N-03](stage-3n-03.md)のビルド環境と変数を使用。dbtはローカルの実験用ブリッジ。コアのビルドはローカルのNode Edge用でありデプロイしない。

```sh
cargo build --release -p shirokuma-server
bash apps/edge/scripts/build-core.sh
bash scripts/stage3f-native.sh --isolated --3n-resume before
bash scripts/stage3f-native.sh --isolated --3n-resume after
LH_TLC_ROWS=2000000 LH_TLC_COMMITS=4 bash scripts/stage3f-native.sh --isolated --3n-compact before
LH_TLC_ROWS=100000000 LH_TLC_COMMITS=61 LH_TLC_INTERVAL=5 bash scripts/stage3f-native.sh --isolated --3n-compact before
```

## 予約の照会

`SELECT SHIROKUMA$STREAM_IS_RESERVED('cd.s.changes') AS busy` はStreamと元表のSELECT権限を検査して文の開始時点の予約を返す。データ有無や失敗を示すフラグではない。予約の取得や消費は行わない。[契約](../spec/snowflake-compat.md) §9.13.1 参照。

dbtの単一MERGEで確定前／確定後の応答前にプロセスを停止した両試行で、再起動直後はTRUE、同一ジョブの再送後はFALSE。予約中の別表へのINSERT SELECTとMERGEはともにCOMMIT_CONFLICT。再送後に新しいイベントを消費できた。通常のSELECTでは再送前に旧区間の1行を読める。外部副作用との一括確定は対象外。強制終了時にPythonのセマフォ回収警告が継続。

## 比較する世代と記録する世代

基準試験で確定直前に停止した後、復旧中にエンジンRSSが増えた。プロセスのサンプルには Stream の evaluate、SnapshotRead の read_tasks、Parquet読取りが含まれた。従来の全区間が管理下のCOMPACTかを判定する方法では、先行する更新があると書換え後の全ファイルが比較候補になる。

通常のStreamで行ポリシー・マスクがない場合、末尾から管理下のCOMPACTが続く間だけ比較対象から除く。管理用の操作記録、replace、追加・削除件数の一致、削除ファイル追加なしを既存判定で検査。外部から管理用の証跡を偽装しない前提。比較に使う最終世代と消費済みとして確定する世代を分離し、出力表のIceberg summaryで終点がCOMPACT後のIDであることを照合する。APPEND_ONLYの混合履歴にこの短縮は適用しない。

200万行、同一行4回更新、確定前停止の同条件比較。試験スクリプトとEdgeは共通で、エンジンだけを変更。再起動後の処理を通じてpsで約20ms間隔に採取したエンジンRSS最大値は、変更前397,936 KiB、変更後238,608 KiB（約40%減）。いずれも差分2行、消費後0行、終点、履歴13区分、200万行の外部照合が一致。確定後停止も変更後の200万行で確認。各1回で他の隔離試験と一部並行。Docker、DuckDBやクライアントのメモリは含めない。

## 1億行での停止と再開

id 11の金額を5秒間隔で1セントずつ61回更新（最初から最後まで約5分）。コンパクションのカタログ転送直前にSQLエンジンを強制停止。結果不明を受けてEdgeを強制停止し、再起動後に元の操作IDで不成立を確認してから新IDで確定。同じ成功IDの再送でスナップショットが増えないことも確認した。

|検査|結果|
|---|---|
|現在とTime Travel|再編成前の123区分と件数・金額が一致|
|更新前からのStream|63世代の末尾1世代を比較から除外。同じ行IDで旧値DELETEと61セント増の新値INSERTのみ|
|更新後からのStream|差分0件|
|消費|出力2件。出力証跡の終点は再編成後のスナップショットID。再読0件|
|DuckDB|旧版と新版のidによる完全外部結合1億行、NULLと内部行IDを含む相違0行|
|再起動後のエンジン|RSS最大284,112 KiB（約277.5 MiB）|

変更前の原因調査では別試行の1億件・1回更新で約15.5 GiBを観測した。更新数・比較するStream・測定間隔が異なるため削減率は200万件の対照試験から求めた。1億件の試験は確定前停止のみ。数時間以上の連続運転、複数の集中キー、途中に複数回の再編成や取消を挟む場合は未評価。

### 3N-07での再照合

1億行の元ログは更新前のStreamで `stream snapshots=63 compact_tail=1`、更新後で `stream snapshots=2 compact_tail=1`。起点は数えない。61回の更新に加え、再編成までに2世代進んだ。元ログは各世代の種別と位置索引の使用を記録していない。3N-07の200万行で転送前停止から復旧した際は、親と同じマニフェスト一覧を持つ復旧用APPENDと、再編成のREPLACEを確認した。1億行の追加世代もこれと整合するが、原記録だけでは種別を断定できない。上記の約40%減は単発比較の観測値で、一般的な削減率としては扱わない。

## 段階判定（3N-06時点）

個人開発の単一Nativeについて、公開データの再現、差分復元、二重消費の拒否、障害再送の範囲で3Nを条件付き完了とし、段階4の小規模な導入例に着手可とする。実利用SQLの持越し、複数モデルの再開、混合履歴のコストは[残存Gap](stage-3f-gap-refresh.md)に継続記載。第三者の新規環境での再現や本番受入は対象に含めない。

## 回帰

Rust SQL 204件、リリース版エンジン単体256件、隔離カタログを使ったStream統合8件、Pythonとdbt 111件、計測・障害注入15件、BI方言16件が通過。エンジンのデバッグ版単体試験はビルド停滞のため中断し、同じ単体試験をリリース版で実行。既定除外のParquetエンコード計測1件は未実施。macOSのリンク時に例外処理性能に関する警告あり。変更ファイルのrustfmt、Ruff、bash構文検査を確認した。
