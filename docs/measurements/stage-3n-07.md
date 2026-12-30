# 3N-07　再送の訂正とStreamの復旧経路

対象は個人開発のローカルNative環境。00a正式採取は未実施、3Eは凍結。公開データの利用条件と投影は[3N-01](stage-3n-01.md)と[3N-02](stage-3n-02.md)を引き継ぐ。

## 是正と検査

- R2　Pythonとdbtは初回の入力拒否に限定して、拒否をSQLiteへ確定してから例外を返す。[INSERTの訂正](../../clients/python/README.md)と[MERGEの訂正](../../clients/dbt/README.md)を参照。過去版の未解決行は未確定を証明できないため書換え不可。1ファイル1消費者を前提とする。
- R3　4万行のParquetで真ん中の行グループを1つ外し、先頭、境界をまたぐ3行、末尾を検査。投影と通常バッチの切り出しの両方で5行の値と順序を照合。Nativeでは差分読取りと消費の両方で位置数と世代数を検査する。
- R5　APPEND_ONLYの混合履歴で実際に省略していない末尾を省略数に含めない。比較不要の全件再編成は従来どおり省略する。
- R6　予約照会の追加パラメーターを拒否。予約の取得と解放を挟み、同一SQLでFALSE、TRUE、FALSEと毎回のキャッシュ非適格を確認。列名を固定するには明示的に別名を指定する。
- R7　[3N-06の実測記録](stage-3n-06.md)に世代数の解釈と測定の限界を追記。

初回の200万行試験では差分と消費終点が正しくても位置索引が使われず、新しい検査が失敗した。転送前停止の復旧用APPENDが更新履歴の末尾に入っていた。復旧マーカー、親のマニフェスト一覧、スキーマIDの一致を確認した場合だけ更新位置の判定からこの世代を除外する。比較用ファイルと消費の終点は変更しない。

## 再現手順

[3N-06](stage-3n-06.md)と同じローカル依存環境で実行する。各コマンドは新しい隔離カタログを使用する。

```sh
cargo test -p shirokuma-sql
cargo test --release -p shirokuma-engine --lib
cargo build --release -p shirokuma-server
PYTHONPATH=clients/python:clients/dbt python3 -B -m pytest -q clients/python/tests clients/dbt/tests
for phase in before before before after; do
  LH_TLC_ROWS=2000000 LH_TLC_COMMITS=4 bash scripts/stage3f-native.sh --isolated --3n-compact "$phase" || exit 1
done
for phase in before after; do
  bash scripts/stage3f-native.sh --isolated --3n-resume "$phase" || exit 1
done
```

## 測定結果

200万行で同じ行を4回更新した。再編成の確定前停止を3回、確定後停止を1回、順に実行した。以下は復旧用APPENDの処理を修正した時点（53cca51）の再起動後エンジンのピークRSS。別のビルドや試験が同一ホストで動作した時間もあり、過去版比の速度・メモリ改善率は算出しない。

|停止位置|ピークRSS（KiB）|更新前Streamの世代数|比較しない末尾COMPACT数|
|---|---:|---:|---:|
|確定前 1|145,664|6|1|
|確定前 2|141,152|6|1|
|確定前 3|142,272|6|1|
|確定後|68,496|5|1|

確定前の中央値は142,272 KiB。更新後のStreamの世代数はそれぞれ2と1。全試行で更新前のStreamを読むときと消費するときに次の行を確認した。

```text
stream indexed files=1 positions=1 snapshots=4 ranges=1
```

レビュー後にトークン完全一致と小表のAPPEND_ONLY検査を追加し、確定前・確定後を各1回再実行した。現行とTime Travelの13区分集計、正味差分2行と行ID、消費終点と再読0行、DuckDBの全行・全列一致を確認。小表ではINSERT後のCOMPACTを含む履歴から新規1行を返し、実際の省略数は `stream snapshots=2 compact_tail=0`。1億行の再測定は行っていない。

dbtのMERGEで確定前と確定後の応答前に停止。各回で予約中の他のINSERTとMERGEはCOMMIT_CONFLICTとなり、再送後に予約解除を確認。エンジンを停止せず通信だけがタイムアウトする場合の並行再送、更新途中の復旧用APPENDを挟む履歴の高速化、外部システムへの転送と消費の一括確定はこの結果から保証できない。

SQL 204件（予約関数の追加試験後にcontrol 69件を再実行）、releaseエンジン単体259件、Python・dbt 122件、障害注入の単体1件が通過。既定除外のParquetエンコード計測1件は未実施。macOSのリンク警告と強制終了時のPythonセマフォ警告あり。3F v8.2の参照元ダイジェストを更新し、計画の静的照合を実施した。正式採取や受入署名は行っていない。

## 独立再レビューと出口判定

Antigravity（Gemini 4 Neon xHigh）の初回再レビューはREQUEST_CHANGES。予約関数の不正構文と別名、未作成・旧台帳に対する破棄、診断ログのトークン完全一致、拒否中の追加抑止、空区間とAPPEND_ONLYの実動作の5件を是正。更新差分の再レビューはAPPROVE。復旧用APPENDの最適化も別途APPROVE。レビュー時点で進行中だったエンジン単体、隔離Stream統合8件、追加したAPPEND_ONLY検査も通過した。試験は毎回独立カタログを使う。任意の破損SQLiteファイルの復旧は対象外。

以上から個人開発の単一Nativeに限定し、公開データでの再現、差分復元、重複消費防止、障害再送について3Nを正式完了と判定する。段階4へ移行可。4-01は第三者が新規環境で小規模データの取得、起動、初回SQL、DuckDB照合、片付けを再現できる導入例を優先する。実利用SQL、複数モデル再開、混合履歴は[残存Gap](stage-3f-gap-refresh.md)として継続する。Cloudflareの本番受入やSnowflake全体との互換性は本判定に含めない。
