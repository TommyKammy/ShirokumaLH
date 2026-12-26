# 3B-03/04 実ローカルエンジン Iceberg 物理移送・復元の仕様と検証記録

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) の 3B-03（停止移送と復元）・3B-04（復元後の機能照合）の物理 Iceberg 部分の補完 |
| 日時 | 2026-12-26（UTC、ローカル実行） |
| 版 | 作業開始時 HEAD `dd713b67f03c3b99fb9aafe02e8bcfc4f70d192c`。既存の未コミット差分がある作業ツリーで、ビルド済みの `target/debug/shirokuma-server` と既存 `deploy/cloudflare/restore_iceberg.py` を使用。アプリ、`restore_iceberg.py`、既存差分・計画・共通仕様書は変更していない |
| 変更範囲 | 新規 `scripts/stage3b-physical.mjs`、`scripts/stage3b-physical.py`、`scripts/stage3b-physical.test.mjs`、`scripts/stage3b-physical.test.py`、本文書のみ |
| 環境 | macOS、Node 26.13.0、uv 0.9.28、Python 3.13.11、fastavro 1.14.0、DuckDB v2.0.1。既存のローカル開発専用 Lakekeeper（`localhost:8181`、warehouse `shirokuma`、バケット `warehouse`）と SeaweedFS（`localhost:8333`）、既定の固定開発設定を使用。他担当の隔離 stack には接続しない |
| 条件 | 合成データのみ。本試験では外部アクセス、秘密・環境ファイルの参照、依存追加、コミット、デプロイや既存Docker・サービス・権限・設定の変更は行っていない。シェルはすべて `rtk` を前置した |

## 1. 目的と範囲

3B-03/04 の Iceberg 側で、合成データの小さな模擬バックアップではなく、**実ローカルエンジンが生成した実 Iceberg 表と共有 CLONE** を取得し、`deploy/cloudflare/restore_iceberg.py` で別々の空バケットへ 2 回移送し、実物のメタデータ・manifest list・manifest・Parquet を読み戻して照合する。既存の実データや他担当の作業環境は変更せず、この試験で新規作成したランダム名の合成表・オブジェクトと一時領域だけを扱う。

- 生成元は既存の事前ビルド済み `target/debug/shirokuma-server` を動的ポートで起動し、既存のローカル Lakekeeper / SeaweedFS に接続する。エンジンの `/v1/tables`、`/v1/statements`、`/v1/clone`（Plan → Register → Inspect）を使う。
- 共有 CLONE はエンジンの `registerTable` 方式で作り、複製元の manifest list・manifest・Parquet をゼロコピーで共有する。
- 移送先は、指示で許可された「ローカルファイルを空バケットに見立てる」方式により、移送ごとに新規作成した空ディレクトリを別バケット名として扱う。移送前は空であることを確認し、`restore_iceberg.py stage` の出力オブジェクトをコピー後に実ファイルを読み戻して次段の入力にする。
- 別 Lakekeeper への登録とその Lakekeeper 経由の SQL 再読込は本試験の対象外とし、隔離 stack での再登録と SQL 再読込は `scripts/stage3b-catalog.mjs` の担当とする（§5）。本試験では移送先の物理 Parquet の行を既存ローカルの DuckDB で SQL 読み戻しして照合する。
- 実データ・既存カタログ項目・既存バケットの他オブジェクトは変更しない。新規作成した名前空間・表・オブジェクトは終了時に削除し、一時ディレクトリも削除する。

## 2. 仕様

### 2.1 実ローカルエンジンで作る合成表と共有 CLONE

`scripts/stage3b-physical.mjs` は実行ごとにランダムな `d_<32桁16進>` 名前空間と `t_<32桁16進>` の表名 2 個を作る。開始前に同名の名前空間・表が存在しないことを確認し、既存資源を再利用しない。

1. 列 `ID BIGINT`・`LABEL VARCHAR` の表を `row_identity: true` で作成する（製品の管理表と同じ v2・行 ID 付き形式）。Lakekeeper の実カタログに登録され、メタデータは実 SeaweedFS の `warehouse` バケット配下に書かれる。
2. 実エンジンの `/v1/statements` で 2 回 INSERT する（1 回目 3 行、2 回目 2 行）。
3. `/v1/clone` の `plan` → `register` → `inspect` を実行する。証跡は `shirokuma.op.<32桁16進>.0`。`register` は元表の現在スナップショットを指す新メタデータを新しい表ルートに書き、元表の manifest list・manifest・Parquet を共有する。`inspect` で新 UUID・場所・証跡・スキーマ・スナップショット一致を確認する。
4. 複製元にだけ 3 回目の INSERT（2 行）を行い、元表と CLONE の現在行が分かれる状態にする。

期待行は、元表のスナップショット順序番号 1・2・3 がそれぞれ 3 行・5 行・7 行、CLONE のスナップショット順序番号 1・2 がそれぞれ 3 行・5 行、元表の現在が 7 行、CLONE の現在が 5 行である。

### 2.2 バックアップ取得と 2 回移送

- Lakekeeper の Iceberg REST で 2 表の現在メタデータ位置を取得し、そのメタデータと表ルートを元に `warehouse` バケットの該当する 2 ルート配下だけを一覧して、全オブジェクトを実際にダウンロードする。ルート外の既存オブジェクトは参照・変更しない。
- ダウンロードした実バイトの SHA-256 で、`restore_iceberg.py stage` が要求する `{bucket, quiescent: true, unsettled: 0, tables, objects}` の `index.json` を作る。表キーは `<namespace>/tables/<table>` 形式。
- 1 回目は元バックアップを移送先バケット 1（新規空）へ `restore_iceberg.py stage --part-bytes 4096 --part-objects 4` で変換し、出力の `objects/` を空のバケットディレクトリへコピーする。コピー後に全キーのバイトを読み戻し、`index.json` の SHA-256 と一致すること、余分・欠落がないことを確認して、読み戻した実バイトから次の移送元インデックスを作る。
- 2 回目は 1 回目の読み戻し結果を移送元、移送先バケット 2（別の新規空）にして同じ操作を行う。
- 部品計画 `parts/*.json` は、各項目のオブジェクト SHA-256・サイズ・範囲・チャンク SHA-256、パート要約のサイズ・SHA-256、全オブジェクトのバイト範囲の連続・重複なし・全被覆を検証する。
- 終了時に、この試験のランダム名前空間・表を Lakekeeper REST から `purgeRequested=false` で削除し、この試験の表ルート配下のオブジェクトだけを削除し、一時ディレクトリを削除する。既存バケット自体は削除しない。オブジェクト削除の前に、取得した完全な専用 prefix（表ルートの末尾 `/` 付き）で `listBucket` した全キーを一覧全体で検査し、1 キーでもその専用 prefix 配下でないキーがあればその prefix の削除を一切行わずエラーにする。

### 2.3 実物の読み戻し照合

`scripts/stage3b-physical.py verify` が 3 段階（元、移送先 1、移送先 2）のローカルに読み戻した実バイトだけを対象に検証する。

- 各表の現在メタデータから `metadata-log` の履歴、全スナップショット、`refs` をたどり、全メタデータ・manifest list・manifest・Parquet を fastavro / gzip 展開で読み直す。参照 URI が対象バケット内の実在オブジェクトで、manifest list の `manifest_length` と Parquet の `file_size_in_bytes` が実サイズに一致し、削除マニフェスト・削除ファイル・非 Parquet・統計ファイル・参照外オブジェクトがないことを確認する。
- オブジェクトの役割（metadata / manifest-list / manifest / data）が同一キーで衝突せず、2 表の参照集合の和がインベントリと完全一致することを確認する。
- 各段階で元表と CLONE が共有する manifest list 2 個・manifest 2 個・Parquet 2 個のキー集合が存在し、3 段階すべてで同じキー集合のまま保たれることを確認する。表メタデータは共有されない（各表で別キー）。
- 全 Parquet を DuckDB で実際に読み、`ID`・`LABEL` の行を取得して manifest の `record_count` と一致することを確認する。各スナップショットの manifest list が参照する生存データファイルの行を合わせ、順序番号ごとの期待行、元表の現在 7 行・CLONE の現在 5 行と一致することを 3 段階すべてで確認する。
- 段階ごとに、表 UUID が 2 表で異なり、移送前後で変わり、`index.json` の `uuids` 対応表が前段の UUID から次段の UUID へ一致することを確認する。`table-uuid`、`location`、`metadata-log[].metadata-file`、`snapshots[].manifest-list` を除いたメタデータ（スキーマ、分割仕様、ソート順、プロパティ、スナップショット ID・順序番号・時刻・summary、`refs`、`snapshot-log` など）が 3 段階で同一であることを確認する。
- 旧バケット名を含むストレージ URI がメタデータ・manifest list・manifest に残らないこと、全ストレージ URI が現在の対象バケットを指すこと、Parquet のバイト列が移送前後で変わらないことを確認する。
- 移送先ディレクトリは空から作成し、コピー後のファイル一覧が `index.json` のキーと完全一致することを確認する。

## 3. 変更したファイル

- `scripts/stage3b-physical.mjs`（新規）— 実ローカルエンジンでの合成表・共有 CLONE 作成、元バケット取得、`restore_iceberg.py` 2 回実行、空ローカルバケットへの配置と読み戻し、検証設定作成、専用 prefix 検査付きの後片付け、結果 JSON 出力。テスト用に URI・表キー・インデックス・専用 prefix 検証関数をエクスポート。
- `scripts/stage3b-physical.py`（新規）— fastavro によるメタデータ・manifest 読み戻し、DuckDB による Parquet 物理行の読み戻し、部品計画・共有 CLONE・履歴・UUID・再配置の検証。
- `scripts/stage3b-physical.test.mjs`（新規）— Node ヘルパーの回帰試験 4 件。
- `scripts/stage3b-physical.test.py`（新規）— 検証ロジックの回帰試験 5 件。
- `docs/measurements/3b-phys.md`（新規、本書）。

既存のアプリ、`deploy/cloudflare/restore_iceberg.py`、既存試験、計画、共通仕様書、依存関係は変更していない。

## 4. ローカル検証記録

### 4.1 実行コマンドと結果

| 実行（すべて `rtk` 前置） | 結果 |
|---|---|
| `rtk node scripts/stage3b-physical.mjs` | 終了コード 0。`ok: true`、検証チェック 81 件すべて合格、失敗 0。表・CLONE 生成から 2 回移送、実物読み戻し、後片付けまで完了 |
| `rtk node --test scripts/stage3b-physical.test.mjs` | 4 件合格、失敗 0（約 0.13 秒） |
| `rtk uv run --offline --with fastavro==1.14.0 python -B scripts/stage3b-physical.test.py -v` | 5 件合格、失敗 0（0.061 秒） |
| `rtk node --check scripts/stage3b-physical.mjs` | 合格 |
| `rtk git diff --check -- scripts/stage3b-physical.mjs scripts/stage3b-physical.py scripts/stage3b-physical.test.mjs scripts/stage3b-physical.test.py` | 差分なし |

### 4.2 最終実行の観測値

最終実行 ID `1f61416565`（合成データのみ）。ランダム名前空間 `d_e2a92fa6f24a4887984a26f10b094193`、元表 `t_22e1531be68b4221a1d0aa7013c07fc3`、CLONE `t_08758381b9e241d59f78c63121b18550`。

| 項目 | 元 | 移送先 1 | 移送先 2 |
|---|---|---|---|
| バケット表現 | 実 SeaweedFS `warehouse` | 新規の空ローカルディレクトリ `s3bphys-1f61416565-d1` | 新規の空ローカルディレクトリ `s3bphys-1f61416565-d2` |
| 実オブジェクト数 | 14 | 14 | 14 |
| 表メタデータ | 元表 1・CLONE 1（別キー） | 同じ 2 キー・内容更新 | 同じ 2 キー・内容更新 |
| 共有オブジェクト | manifest list 2、manifest 2、Parquet 2 | 同じキー集合 | 同じキー集合 |
| 分割計画 | 対象外（元バケット列挙） | 10 パート、14 チャンク、14 項目、27,549 バイト | 10 パート、14 チャンク、14 項目、27,550 バイト |
| 読み取った実 Parquet 行 | 7（3 データファイルの合計） | 7 | 7 |
| 元表の現在行 | 7 | 7 | 7 |
| CLONE の現在行 | 5 | 5 | 5 |
| スナップショット順序番号ごとの行 | seq 1: 3、seq 2: 5、seq 3: 7 | 同左 | 同左 |
| CLONE のスナップショット | seq 1: 3、seq 2: 5 | 同左 | 同左 |
| 元表 UUID | `01a2b1c1-6c41-7406-b8fb-66137e7cf8c8` | `499e9001-2473-5f4c-bef5-d3bf39c5d430` | `672e37ef-ae3d-57c3-88d7-a1013b182e42` |
| CLONE UUID | `01a2b1c1-6cf7-75fb-869a-474f88eaa74d` | `91d35636-fe26-5046-b411-4641b57e4f25` | `cbf26e44-a6d2-5c65-804d-f2b72853a726` |

実物の manifest と Parquet は、元は実 SeaweedFS からダウンロードした実バイト、移送先は空ディレクトリへコピー後に読み戻した実バイトを検査した。元表は 2 回の INSERT の後、複製作成、さらに 1 回の INSERT を行ったため、元表の 3 スナップショットと CLONE の 2 スナップショットの履歴・共有マニフェスト・共有データが 2 回の移送後も保持され、移送先ごとに表 UUID と場所だけが新しいバケットへ更新された。移送後は表 UUID が `old -> new1 -> new2` と変化し、共有キーと Parquet のバイト列は変わらず、旧バケット URI も残らなかった。メタデータ・manifest list・manifest・Parquet の全参照が実在オブジェクトと一致し、部品計画の全チャンクがオブジェクト全体を重複・欠落なく覆った。

### 4.3 後片付けの確認

最終実行後、この実行のランダム名前空間は Lakekeeper で 404（削除済み）、元表ルート `01a2b1c1-6c41-7406-b8fb-66137e7cf8c8/` と CLONE ルート `01a2b1c1-6cf7-75fb-869a-474f88eaa74d/` の `warehouse` バケット一覧は各 0 キー、一時ディレクトリと `scripts/__pycache__` は残っていないことを確認した。削除前の専用 prefix 検査は、完全な prefix 配下のキーだけを受理し、prefix 外・不完全 prefix・`..` を含むキーを拒否することを回帰試験で確認した。既存の名前空間・オブジェクト・`warehouse` バケット・ローカルサービス設定は変更していない。

### 4.4 追加した回帰試験

1. `scripts/stage3b-physical.test.mjs`
   - S3 URI・物理表キーの形式検証（安全でないキー、別バケット、表キー不正の拒否）。
   - バックアップインデックスの quiescent 形状・オブジェクトのソート・空インベントリ・不正 URI・不安全キー・不正チェックサムの拒否。
   - SHA-256 の一致。
   - クリーンアップの専用 prefix 検査（完全な prefix の受理、末尾 `/` なし・不正 prefix・prefix 外キー・`..` を含むキー・prefix 自身の拒否）。
2. `scripts/stage3b-physical.test.py`
   - メタデータの再配置正規化（UUID・場所・履歴・manifest list だけを無視し、プロパティやスナップショット ID の変化は検出）と v1・統計ファイルの拒否。
   - 部品計画の全被覆の受理と、範囲の欠落・重複、チャンク改ざんの拒否。
   - Avro のバイト列フィールドを含む値の走査で型エラーにならないこととストレージ URI 文字列の列挙。
   - DuckDB による実 Parquet の行読み戻し。

### 4.5 再実行

リポジトリ直下で、既存のローカル Lakekeeper / SeaweedFS と事前ビルド済み `target/debug/shirokuma-server`、既存の uv キャッシュ・DuckDB がある状態で実行する。ビルド・依存追加は行わない。一時ディレクトリと合成カタログ項目・オブジェクトは終了時に片付ける。

```bash
rtk node scripts/stage3b-physical.mjs
rtk node --test scripts/stage3b-physical.test.mjs
rtk uv run --offline --with fastavro==1.14.0 python -B scripts/stage3b-physical.test.py -v
```

## 5. 未済・制限

- **本試験の限定と再登録の分担。** この試験は、移送先の別々の新規空ローカルディレクトリへコピーした実 Iceberg ファイル（メタデータ・manifest list・manifest・Parquet）を読み戻して照合するところまでを担当する。隔離 stack へのカタログ再登録と SQL 再読込は別担当の `scripts/stage3b-catalog.mjs` が担当する。本試験では移送先の実 Parquet を DuckDB の SQL で直接読み戻して照合し、カタログ再登録後のエンジン SQL 再読込は行っていない。この限定は結果 JSON の `limitations`（`status: "out_of_scope"`）にも記録する。
- **移送先バケットはローカルディレクトリ表現。** 指示の「ローカルファイルを空バケットに見立ててもよい」に従い、移送先 1・2 はそれぞれ新規の空ディレクトリとして扱った。実 SeaweedFS の新規バケットへのアップロードと読み戻しは本試験の対象外で、行っていない。
- **対象外。** Account/DO/D1 の台帳移送、停止点の凍結、Task・Pipe・GC、Lakekeeper の登録を伴う復元後 SQL、WAP の実エンジン結合、削除ファイル・削除マニフェスト、本番 Cloudflare、実 R2、利用者受入は今回の変更範囲外。合成表は行 ID 付き v2 の単純な INSERT と `registerTable` CLONE（共有 manifest list・manifest・Parquet）に限定し、削除・スキーマ進化・分割仕様変更は含めていない。
- **回帰範囲。** 端末の既存ローカルサービスを使う結合は `stage3b-physical.mjs` の実行で確認し、追加した単体回帰試験は外部サービスなしで実行できる。全体フォーマット、全試験スイート、他担当の試験、コミット、デプロイは実行していない。完了判定は Codex 担当。
