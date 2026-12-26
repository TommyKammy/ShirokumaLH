# 3B-03 Iceberg側（停止移送・復元の変換）仕様と検証記録

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) 3B-03 の Iceberg 側（R3-05 の Iceberg 変換と復元先候補） |
| 基準 | [段階3 着手前の再現記録](stage-3-baseline.md)、[ADR-0003](../adr/0003-maintenance.md)、[ADR-0004](../adr/0004-account-checkpoint.md) |
| 日時 | 2026-12-26（UTC、ローカル実行） |
| 版 | 作業開始時 HEAD `dd713b6` に、並行担当の未コミット変更がある作業ツリー。Codex レビュー指摘（累積 `metadata-log` と真の循環の区別）への修正を含む。本担当の変更は下記の3ファイルのみ |
| 環境 | macOS、既存の uv キャッシュ内の Python 3.13.11 と fastavro 1.14.0。合成データのみ。外部アクセスなし |
| 変更範囲 | `deploy/cloudflare/restore_iceberg.py`、`deploy/cloudflare/test_restore_iceberg.py`、本文書。計画・共通仕様書・既存差分は変更していない |
| 対象外 | 実 Account/DO/D1 台帳、停止点の凍結、2,999・3,000・3,001・20,000件の往復、実 R2/Basin Catalog/REST 登録、Task・Pipe・GC、本番、人による受容。完了判定は Codex 担当 |

## 1. 目的と範囲

3B-03 のうち、Iceberg v2 の停止済みバックアップを別バケット向けに変換し、登録計画と転送用の分割計画を作るオフライン処理（`restore_iceberg.py`）を対象とする。クラウド資格情報は扱わない。既存の `prepare`・`stage`・`audit_commit` の役割を保ちつつ、次を満たすように変更した。

1. 移送集合内で共有される CLONE のマニフェスト・マニフェストリスト・Parquet ファイルを、参照元ごとに複製・削除せず1オブジェクトとして維持する。参照先の論理表が既にカタログから消え、共有ファイルだけが元表の場所に残っている複製先も扱える。
2. メタデータ履歴（`metadata-log`）、スナップショット履歴（`snapshots`、`snapshot-log`）、WAP の名前付きブランチと候補スナップショット、`refs`、プロパティの操作証跡・行IDを維持する。
3. 大容量の転送を、オブジェクト単位だけでなく大きなオブジェクト内のバイト範囲にも分割したパート計画で扱う。データ本体はストリーミングで検証・コピーし、メモリ上に全データを展開しない。
4. 途中失敗時に不完全な出力を完成扱いせず、同じ変換の再開では既存の検証済みファイルを上書きせず再利用する。別変換・改変済み・完成済み・無関係な既存先は上書きを拒否する。
5. 復元先を次の移送元にして2回目の移送を行い、UUID が再度更新され、共有・履歴・WAP が維持されることを確認できる。

## 2. 仕様

### 2.1 入力と移送集合

`index` は `bucket`、`quiescent`、`unsettled`、`tables`、`objects` を持つ。`bucket` と変換先は有効なバケット名で、同一では拒否する。`quiescent` は `true`、`unsettled` は真偽値でない整数 `0`、`tables` と `objects` は空でない辞書である。

- `objects` のキーは `[a-zA-Z0-9_./-]+` で、空・`.`・`..` の区間を持たない。値は64桁小文字16進の SHA-256 とし、読み込んだ全オブジェクトの実ハッシュと一致しなければ拒否する。
- `tables` の名前は `<db>/tables/<table>` 形式、値は元バケットの現在の `.metadata.json` の URI。メタデータは Iceberg v2 に限定し、表 UUID は正規形の UUID で重複を拒否する。現在のメタデータは表の `location` 配下にあり、表の場所同士は重複・包含を拒否する。
- `metadata-log` の各メタデータファイルはその表自身のルート配下にあり、表 UUID と場所が履歴全体で一致する。履歴は最新メタデータから過去メタデータへの参照グラフ（DAG）として扱い、`C -> [A, B]` かつ `B -> A` のような累積 `metadata-log` の共有祖先を受理する。同じメタデータの `metadata-log` 配列内に同じファイルを重複して列挙した場合は拒否し、参照グラフの探索で探索中の祖先へ戻る真の循環（自己参照、2世代以上の循環）だけを `cyclic metadata history` で拒否する。
- 最終的に、`objects` に列挙された全オブジェクトが、いずれかの表のメタデータ・マニフェストリスト・マニフェスト・データファイルとして参照されていなければ拒否する（余分なファイルを黙って持ち込まない）。同じキーが複数の役割（メタデータ、マニフェスト、マニフェストリスト、データ）を兼ねることも拒否する。

**移送集合**は、この `objects` に列挙されハッシュを確認したオブジェクト集合を指す。Iceberg の参照 URI が元バケットの移送集合内のキーを指す場合は、別の表のルート配下や、カタログから除去された元表の旧ルート配下でも共有参照として受理する。移送集合外のバケット・未列挙キー・欠落キーは `foreign or missing object` で拒否する。

### 2.2 共有 CLONE の維持

- 表・マニフェストリスト・マニフェスト・データファイルの参照先が同じキーの場合、出力でも同じキーに1回だけ書き出し、各参照を同じ変換先 URI に更新する。参照元ごとに複製を作ったり、片方の参照だけを削除したりしない。
- 共有マニフェストリストと共有マニフェストは、変換後の内容（データパス、マニフェストパス、長さ）を1回計算してキャッシュし、すべての参照元が同じ変換結果を使う。
- マニフェストリストの `manifest_path` と `manifest_length`、マニフェスト内の `data_file.file_path` を更新し、元のファイル長・データファイル長と実体が一致することを確認する。
- 削除マニフェスト（`content != 0`）、削除ファイル、Parquet 以外、削除ベクタ参照（`referenced_data_file` が非空）、統計ファイル（`statistics` / `partition-statistics` が非空）は拒否する。
- CLONE の元表が移送集合から外れた場合は、複製先のメタデータが参照する移送集合内の共有ファイルだけを残して扱える。移送集合に含まれない参照は拒否する。
- `audit_commit` で作った `events` と `events_archive` の組み合わせも同じ規則で扱う。`events` のスナップショットが `events_archive` のマニフェストリスト・マニフェスト・Parquet を参照している場合、各オブジェクトを1回だけ変換し、両表が同じ変換先キーを参照する状態を維持する。`events` 側の調整済みスナップショット時刻やプロパティ、`audit_commit` の条件と出力は変更しない。

### 2.3 履歴・WAP・メタデータの保全

書き換えるのは物理配置に関する次の値だけとする。

- 表メタデータの `table-uuid`（表ごとの新しい対応 UUID）と `location`（変換先バケット）
- `metadata-log[].metadata-file`（同じ表ルート内の履歴ファイル、全履歴ファイルの UUID・場所も同様に書き換え）
- 各 `snapshots[].manifest-list`（全スナップショット。main の祖先・過去時点・WAP の候補ブランチを区別せず保持）
- マニフェストリストの `manifest_path` と `manifest_length`
- マニフェスト内の `data_file.file_path`（Parquet の内容は変更しない）

次は変更せず保持する。

- スキーマ、分割仕様、ソート順、ID 群、`snapshot-id`、`parent-snapshot-id`、`sequence-number`、`timestamp-ms`、`summary`（WAP 証跡を含む）
- `snapshot-log` と `refs`（`main` と WAP などの名前付きブランチ・タグ、参照先スナップショット ID）。`refs` の参照先がスナップショットに存在することは検証する
- `current-snapshot-id`、`last-sequence-number`、プロパティ（操作証跡・行 ID を含む）
- 表ごとのメタデータ圧縮方式（gzip または非圧縮）。gzip は `mtime=0` で決定的に再圧縮する
- 非圧縮 Avro のヘッダメタデータと同期マーカー。書き換え後のレコードを読み戻して一致を確認する

これにより、同じ入力と同じ変換先からは同一の UUID 対応表・メタデータ・Avro バイト列が得られ、中断後の再実行でも既存結果と一致させられる。メタデータ内に変換先以外の `s3://` が残る場合は拒否する。

### 2.4 出力形状と決定 UUID

`prepare(index, read, target)` は従来どおり次の4キーを返す。

```json
{"bucket": "target", "tables": {"db/tables/t": "s3://target/..."}, "uuids": {"source-uuid": "new-uuid"}, "objects": {"key": "sha256"}}
```

`stage(source, target_bucket, output)` の `index.json` は同じ4キー（`bucket`、`tables`、`uuids`、`objects`）を維持し、転送用の `parts` を追加する。

新しい表 UUID は次の決定的な UUIDv5 とする（元 UUID と一致することは拒否する）。

```text
uuid5(NAMESPACE_URL, "shirokuma-iceberg-restore-v1/<source>/<target>/<table-name>/<source-uuid>")
```

同じバックアップと同じ変換先名では再実行・中断再開で同じ対応表になる。2回目の移送では、復元後の UUID をキーとして、さらに新しい変換先に対して別の UUID を割り当てる。

### 2.5 大容量分割

`stage` は転送計画を `parts/000000.json` のような連番 JSON に分割する。

- 既定は `part_bytes = 16 MiB`、`part_objects = 1000`（1パートに含める項目＝チャンク数の上限）。CLI の `--part-bytes` / `--part-objects` で変更できる。
- 各パートは `{format: 1, bucket: target, part: N, items: [...]}`。各項目は `{key, object_sha256, size, offset, length, sha256}` で、1オブジェクトの連続したバイト範囲（最大 `part_bytes`）とそのチャンクの SHA-256 を表す。
- 大きなオブジェクトは複数項目・複数パートに分割され、オフセットと長さの総和が元オブジェクト全体を重複・欠落なく覆う。小さなオブジェクトは1項目にまとめられ、バイト上限と項目数上限でパートが閉じられる。
- `index.json` の `parts` は各パートの `path`、`sha256`、`size`、`items`、`bytes` を持つ。オブジェクト本体は従来どおり `objects/<key>` に1回だけ置き、分割計画はその範囲を参照する（データを二重に保持しない）。
- `stage` は検証・コピー・パート計算のすべてでオブジェクトデータをチャンク単位に読み、全データをメモリへ展開しない。`prepare` は既存 API の戻り値互換のため全オブジェクトをバイト列で返す。
- パートの順序、JSON の内容、ハッシュは決定的で、再実行・再開で同一になる。

### 2.6 中断・再開・上書き拒否

- `stage` は出力ディレクトリを作る前に、入力 index、全オブジェクトの SHA-256、メタデータ・マニフェスト・履歴の整合性、移送集合の完結性をすべて検証する。不正な入力では新しい出力先を作らない。
- 出力先には最初に `.restore-state.json` を書き、`format`、元バケット、元 `index.json` の SHA-256、変換先バケット、パート設定、出力計画の SHA-256 を記録する。ファイル書き込みは出力内の `.staging/` に一時ファイルを作り、`os.link` で新規パスのみ作成する（既存ファイルは上書きしない）。
- 完了マーカーは最後に書く `index.json` だけとする。中断時は `index.json` が存在せず、`.restore-state.json` と書きかけの出力が残る。
- 同じ出力先の再実行は、状態ファイルの全項目が再計算した計画と完全一致する場合だけ再開する。既存のオブジェクトとパートはサイズ・SHA-256・内容を検証し、一致すれば変更せず再利用する。一致しない改変済みファイル、未知の追加ファイル、別の入力・変換先・パート設定の状態は `FileExistsError` で拒否し、既存内容を書き換えない。
- 完成済み（`index.json` あり）、無関係な既存ディレクトリ、既存ファイル・シンボリックリンク、出力先をバックアップ内またはバックアップを出力内に含む配置は拒否する。出力先の状態ファイルがない既存ディレクトリも再開せず拒否する。
- 完了後は `.staging/` と状態ファイルを片付け、`objects/`、`parts/`、`index.json` だけを残す。元バックアップは変更しない。
- 書き込みの競合・既存先の上書きはローカル出力では拒否する。クラウド上への PUT は従来どおり呼び出し側が `If-None-Match: *` と読み戻し照合を行い、既存オブジェクトの内容一致を確認できない限り停止する前提を保つ。

### 2.7 audit コマンド

`audit_commit` は変更していない。空の Pipelines 監査表に対する条件付きコミット（`assert-table-uuid`、`main` 未設定の要求、追記スナップショットの時刻調整、元文書を変更しないこと）の既存契約と試験を維持する。`audit_commit` の結果を適用して作った `events` が `events_archive` の共有ファイルを参照する状態も、移送集合内共有として変換・2回移送できることを試験する（§2.2）。

## 3. 変更ファイル

- `deploy/cloudflare/restore_iceberg.py`: 移送集合内共有参照の受理、累積 `metadata-log` の共有祖先と真の循環・同一log重複の区別、履歴・WAP の検証と保持、決定的 UUID・Avro 同期マーカー、大容量パート計画、ストリーミング検証・コピー、中断再開、上書き拒否、CLI オプション追加。
- `deploy/cloudflare/test_restore_iceberg.py`: 既存6件を維持・新仕様に合わせて共有マニフェストの境界試験を更新し、回帰試験9件（今回の履歴DAG・真の循環・`events`/`events_archive` 共有の3件を含む）を追加。
- `docs/measurements/3b-ice.md`: 本文書。

## 4. ローカル検証記録

| 項目 | 内容 |
|---|---|
| 日時 | 2026-12-26（UTC） |
| 環境 | macOS（ローカル開発機）、既存の uv キャッシュ内 Python 3.13.11・fastavro 1.14.0、合成データのみ |
| 対象 | `deploy/cloudflare/test_restore_iceberg.py` と `restore_iceberg.py` のローカル実行、CLI の別プロセス実行 |
| 除外 | 実 R2/Basin Catalog、REST `registerTable`、実 Pipelines 監査表、Account/DO/D1、Wrangler、本番、人による受容 |

### 実行コマンド

既存のローカル依存だけを使用し、`-B` でリポジトリ内にキャッシュを作らない。

```bash
rtk uv run --offline --with fastavro==1.14.0 python -B deploy/cloudflare/test_restore_iceberg.py -v
```

既存のローカル依存（uv キャッシュ内の Python 3.13.11 + fastavro 1.14.0）だけを使用した。結果は **15 tests、失敗0**（`OK`、約0.43秒）。

追加した回帰試験と確認内容:

1. `test_shared_clone_history_and_wap`: 元表と CLONE 表がメタデータ履歴・共有マニフェストリスト・共有マニフェスト・共有 Parquet・WAP 候補ブランチを持つ合成バックアップを変換。両表の UUID が別々に更新され、共有参照は同じ変換先キーを1回だけ指し、履歴・`refs`・`snapshot-log`・プロパティ・WAP の親・証跡・データが保持されることを確認。
2. `test_shared_clone_after_source_removed`: 元表がカタログから消え、登録が複製先だけでも、移送集合内に残る旧元表ルートの共有マニフェストリスト・マニフェスト・Parquet を変換して維持できることを確認。
3. `test_shared_reference_refusals`: 移送集合外の未列挙・別バケット参照、別表ルートのメタデータ履歴、スナップショットに存在しない `refs`、重複 UUID、循環履歴、重複する表ルートをそれぞれ拒否することを確認。
4. `test_large_split_and_determinism`: 150バイトの Parquet を含む合成バックアップを `part_bytes=64`、`part_objects=3` で分割し、複数パート、チャンク範囲の連続性・ハッシュ・全体一致、共有オブジェクトが1キー1回であること、`index.json` の `bucket`/`tables`/`uuids`/`objects` と `parts` を確認。同一入力の `prepare` 再実行と別出力への `stage` 再実行がバイト単位で一致することを確認。
5. `test_interruption_resume_and_overwrite_refusal`: オブジェクト書き込み途中と `index.json` 書き込み直前の中断で `index.json` が存在しないこと、同じ変換の再開が完了済みオブジェクト・パートの inode と内容を変えずに成功すること、改変済み途中出力・別変換先・別パート設定・無関係ディレクトリ・既存ファイル・完成済み出力の上書き拒否、破損入力で出力先を作らないこと、出力先がバックアップ内の拒否を確認。
6. `test_second_transfer`: 1回目の `stage` 出力を次のバックアップとして組み立て（`bucket` と登録 URI を1回目の変換先に変更）、2回目の `stage` を実行。全表 UUID が再度別値になり、共有マニフェストリスト・マニフェスト・Parquet、メタデータ履歴、WAP の `refs`・スナップショット・プロパティ・データ、出力形状が維持されることを確認。
7. `test_cumulative_metadata_history_and_second_transfer`: 4世代の累積履歴 `D -> [C, B, A]`、`C -> [B, A]`、`B -> [A]`、`A -> []` を変換し、共有祖先を循環として拒否せず全ファイルの UUID・場所・履歴パスを更新し、圧縮方式・プロパティ・履歴の順序と時刻を保持することを確認。復元先を次の移送元にする2回目移送でも、さらに新しい UUID への更新と履歴・共有の維持を確認。
8. `test_metadata_history_duplicate_and_cycle_refusals`: 同一 `metadata-log` 内の重複 `[C, C]` を `duplicate metadata log entry` で拒否し、`A <-> B` の2世代循環と `A -> B -> C -> A` の3世代循環を `cyclic metadata history` で拒否することを確認。
9. `test_audit_events_archive_shared_transfer`: `audit_commit` の出力（識別子・前提条件・追記スナップショットの時刻調整）を確認し、その更新を適用して `events_archive` のマニフェストリスト・マニフェスト・Parquet を共有する `events` メタデータを作成。1回目と2回目の移送で、共有参照が同じ変換先キーを1回だけ指し、両表の UUID・場所、`events` の調整済み時刻・プロパティ・`refs`・親スナップショット、`events_archive` の元時刻・プロパティ、データが保持されることを確認。

既存6件（`test_copy`、`test_history`、`test_manifest_bounds`、`test_no_overwrite`、`test_refusals`、`test_audit`）も合格。`test_manifest_bounds` は移送集合内の共有マニフェストを受理し、移送集合外参照と削除マニフェストを拒否する新仕様に合わせた。

### CLI の別プロセス確認

同じ合成バックアップを別々の Python プロセスから `restore_iceberg.py stage ... --part-bytes 64 --part-objects 3` で2回変換し、`index.json`・`objects/`・`parts/` がバイト列まで一致すること（9オブジェクト、59パート）、完成済み出力への同一コマンドが拒否されることを確認した。一時ディレクトリは終了時に削除した。

## 5. 未済・制限

- 実 R2・Basin Catalog・Iceberg REST への登録、Pipelines 監査表への `audit` コミット、`If-None-Match` を使った実アップロードと読み戻しは、資格情報・外部アクセス禁止のため未実施。ローカル変換・分割計画・ローカル上書き拒否までを検証した。
- 停止点の凍結、Task・Pipe・GC の停止と再開、アカウント正本の 2,999・3,000・3,001・20,000件の移送、AI 台帳、D1・監査の復元は他担当または 3B-04 の範囲で、本文書では扱っていない。
- 統計ファイル、削除ファイル・削除マニフェスト、非 Parquet データ、圧縮 Avro、移送集合外参照、同一 `metadata-log` 内重複、真の循環履歴は拒否する（黙って通さない）。累積 `metadata-log` の共有祖先は許可する。実 Iceberg エンジンが生成した全形式のメタデータ・マニフェストでの往復は合成データで確認した範囲に限る。
- `events`/`events_archive` の共有移送は `audit_commit` の合成出力に更新を適用して検証した。実 Pipelines 監査表・カタログ登録・実 `audit` コミットは外部アクセス禁止のため未実施。
- 中断・再開は同じ出力ディレクトリに対する単一実行者を前提とし、並行実行の排他やネットワークファイルシステムでの `os.link` 非対応は保証しない。`prepare` は既存 API 互換のため全オブジェクトをメモリに返す。CLI の `stage` はオブジェクトデータをストリーミングするが、メタデータ・マニフェストの書き換えとパート計画はメモリ上で扱う。
- `audit_commit` のロジックは変更していない。WAP の保持は合成メタデータで確認し、実 WAP エンジンとの結合復元は 3B-04 に残る。
- 依存追加、外部アクセス、秘密・環境ファイル参照、コミット、デプロイ、全体フォーマットは行っていない。完了判定は Codex 担当に委ねる。
