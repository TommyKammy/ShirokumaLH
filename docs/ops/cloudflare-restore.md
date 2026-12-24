# 元環境を保持する Cloudflare 復元手順

[1A-11 の実測](../measurements/1a-11-restore.md#元環境を保持した再試験)で確認した、小規模な停止移送の手順。元のカタログ・バケット・DO・D1 を残して、同じアカウントの別環境で検証する。切替を決めるまで元環境が正本。二重書き込みは行わない。

## AI の利用記録がある場合

[AI 接続の停止手順](ai-governance.md) に従い、元と先の両方で外部送信を止める。配備に保存する経路や資格情報は移送しない。復元先の日次予算は 0 に保つ。

- Account DO の DB は版 1。移送ファイルは AI 台帳がある場合に版 2 とし、権限ログと同じ停止地点の `ai_ledger` と `ai_ledger_day` を必ず対で移す。行を間引かない。移送元と同じ版の保守ツールを使用する。
- 版 2 のインポート前に、空の復元先で [AiLedger](../../apps/edge/src/ai/ledger.ts) の初期化も済ませる。試行別の予約・精算額、未精算の試行 ID、元の UTC 日ごとの合計を再出力して照合する。未精算を 0 に書き換えたり再送したりしない。
- AI 台帳のない旧形式（版 1）も復元できる。当日の利用履歴が完全と証明できなければ、翌 UTC 日以降まで予算を戻さない。復元先で送信を再開する前に、元の送信停止と切替先の経路・料金版を確認する。

## 1. 停止と取得

1. [費用と停止方法](cloudflare-cost-guard.md)を確認し、作業記録に元と先のリソース ID を別々に記入する。復元先の Worker、サービスバインド、DO、D1、Warehouse、R2、カタログ、監査経路をすべて分離する。書き込み先は復元先だけに限定する。復旧用の鍵・認証情報、エクスポート、変換結果はアクセスを制限して保管する。
2. 通常の入口、外部の書き手、回収と compaction を止める。実行を終え、Warehouse を停止する。`SHOW LIMITS` で稼働・隔離が0、最古の未決着が NULL であることを確認する。台帳の未決着・未公開の変更があれば先に元環境で解消する。古い表 UUID を使って進行中の操作を別の表で再開しない。
3. Account DO の監査キュー2種が空になり、Pipelines が最後のイベントをカタログに反映するまで待つ。DO の送信完了だけでは不十分。監査イベント ID と最後のクエリ ID を突合する。版、鍵の版、DO と D1 の復旧地点、カタログの表名・UUID・メタデータ位置・現行スナップショットを同じ作業記録に残す。
4. Account DO は保守用ビルドだけで [exportAccount(storage, namespace)](../../deploy/cloudflare/restore-account.mjs) を使う。`storage` は account の `ctx.storage`。検証者限定の経路で、通常のリクエストを止めて扱う。配布版に移送 API はない。DB 版1、1〜2,999件の連続した正本ログと監査名前空間を対象とする。D1 は Wrangler の `d1 export` で取得する。
5. R2 の全対象をキーどおりに `backup/objects/` 以下へ保存し SHA-256 を計算する。取得前後で DO、D1、カタログ、R2 一覧とハッシュを再比較し、違いがあれば取得し直す。スナップショット配列は ID 順に揃えて比較する。次の形で `backup/index.json` を作る。例の値を実測値に置き換え、全表と全ファイルを列挙する。停止と未決着件数は作業者が確認する値で、変換ツールは稼働状態を取得しない。

```json
{
  "bucket": "source-lake",
  "quiescent": true,
  "unsettled": 0,
  "tables": {"d_example/tables/t_example": "s3://source-lake/path/to/current.gz.metadata.json"},
  "objects": {"path/to/current.gz.metadata.json": "SHA-256 hex"}
}
```

## 2. 別バケット用のコピーを作る

リポジトリのルートから実行する。Python 3.13 と fastavro 1.14.0 で確認した。変換はローカルで行い、全ファイルをメモリに展開する。

```bash
umask 077
python3.13 -m venv "$WORK/env"
py="$WORK/env/bin/python"
"$py" -m pip install --only-binary=:all: fastavro==1.14.0
"$py" -B deploy/cloudflare/test_restore_iceberg.py
"$py" -B deploy/cloudflare/restore_iceberg.py stage "$WORK/backup" "$TARGET_BUCKET" "$WORK/stage"
```

- `WORK` はバックアップの親となる専用ディレクトリ、`TARGET_BUCKET` は新しいデータバケット名。既存の出力先は使えない。`stage/index.json` が最後に作られるまで転送しない。再試行時も同じ変換結果と UUID 対応表を使う。
- 同じ表 UUID を同じアカウントで再登録すると409になった。コピーでは表単位で UUID を新規発行し、履歴のメタデータにも同じ対応を適用する。メタデータ、マニフェストリスト、マニフェストの参照と長さを更新する。Parquet、行 ID、論理表 ID、field ID、スナップショット ID、確定済みの操作証跡、正本ログには手を加えない。
- 対象は Iceberg v2、JSON または gzip のメタデータ、非圧縮 Avro、表内の Parquet データ。統計ファイル、削除ファイル、他表の参照、参照切れ、余分なファイル等で停止した場合、元のファイルを削って通さない。別形式や大規模表は個別に検証する。

## 3. 復元先だけに登録する

1. 空の復元先で同じ監査名前空間に Pipelines 専用の空の `events` を作る。入力を閉じ、ほかに表がないことと R2 に想定外のオブジェクトがないことを確認する。復元先の認証秘密は交換し、結果用バケットは空にする。
2. `stage/index.json` のバケットと登録先を確認し、各キーを `If-None-Match: *` で PUT する。全件読み戻して出力側の SHA-256 を照合する。すでに存在する場合は上書きせず、同じ計画の同じ内容と確認できない限り停止する。
3. 復元先の Iceberg REST の config が返す prefix に従い、必要な名前空間だけを作成する。`POST …/namespaces/{namespace}/register` に `{"name":"表名","metadata-location":"変換後の URI"}` を送る。データ表は元の物理名、監査表は `events_archive` とする。登録後の新 UUID、現行スナップショット、スキーマ、分割仕様、プロパティを照合する。409や応答喪失時は登録先を再取得し、元カタログの削除や別 UUID での再投入をしない。
4. 同じ復元先の `events_archive` と `events` を読み、各応答の `metadata` 部分だけを保存する。下記で生成した要求を復元先の `POST …/namespaces/{namespace}/tables/events` に1回送る。空の表 UUID と main 未設定を条件に、追記だけの連続した履歴を接続する。カタログ上の追加時刻だけを調整し、監査イベント時刻は保持する。応答不明時は main と履歴を読み直す。両表は復元先内でファイルを共有するため、片方だけの purge や自動回収は禁止する。ファイルを共有したままの表を次回の移送元にする場合も、この変換の対象外となる。

```bash
"$py" -B deploy/cloudflare/restore_iceberg.py audit "$TARGET_BUCKET" "$AUDIT_NAMESPACE" \
  "$WORK/archive.json" "$WORK/empty.json" "$WORK/commit.json"
```

5. 復元先 D1 だけにエクスポートを読み込み、[認証消去 SQL](../../deploy/clear-auth.sql) を適用する。復元先 DO は通常の入口を閉じ、版1の空の表を初期化した状態で `importAccount(storage, namespace, backup)` を実行する。インポートは1トランザクションで読み戻しまで行う。空の監査キューの連番と cutoff は新規開始する。
6. 移送用処理を外し、[復元 ID](../../deploy/cloudflare/README.md#更新障害復旧の確認項目) を新規設定して通常版で起動する。メール認証の発行者となる `PUBLIC_URL` は維持する。検証時は Access で制限した入口から非公開の別サービスへ振り分け、通常の利用者には経路の選択を許さない。

## 4. 照合と中止条件

旧 Cookie と旧 SQL トークンの拒否、再ログイン、閲覧と書き込み拒否、元のクエリ ID、元の INSERT の再送、物理行 ID を照合する。リハーサルでは復元先だけに列と行を追加し、同じ操作 ID で再送して、新しい履歴も確認する。元にログインすると監査が増えるため、その前に元の DO・D1・カタログ・全ファイルを取得時と比較する。最後に元のトークンで元の表を読み、追加した列・行・操作履歴が存在しないことを確認する。

不一致なら復元先の入口を閉じ、証跡を保全して中止する。リハーサル後は検証用資源と短期資格情報だけを撤去する。実際の切替時は試験書き込みを含む複製を昇格させず、最終停止時点で取り直す。切替後の書き込みがある状態で元へ単純に戻すと、切替後の変更を失う。両方を停止して差分を照合する。
