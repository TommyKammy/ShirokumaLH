# 3B-04 物理結合（カタログ・バケット移送）仕様と検証記録

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) の 3B-04（復元後の機能照合、R3-05）のうち物理カタログ結合 |
| 日時 | 2026-12-26（UTC、ローカル実行） |
| 基準 | 作業開始時 HEAD `dd713b6`。並行担当の既存差分がある作業ツリーで、本担当は下記の新規ファイルだけを追加した |
| 対象 | `scripts/stage3b-catalog.mjs`（新規）、`scripts/stage3b-catalog.test.mjs`（新規）、この記録（新規） |
| 環境 | macOS 開発機、Node 26.13.0、既存 uv キャッシュの Python 3.13.11 + fastavro 1.14.0、ローカル Lakekeeper v0.15.1（`localhost:28181`）、SeaweedFS（`localhost:28333`）、既存 `target/debug/shirokuma-server`。合成データのみ |
| 条件 | ローカル固定開発値だけを使用。本番接続・Docker 操作・外部アクセス・秘密や環境ファイルの読み込み・依存追加・コミット・デプロイ・全体フォーマットは行っていない。元ウェアハウスと元バケットは読み取り専用 |

## 1. 目的と範囲

3B-04 のローカル物理結合として、3B-04 担当が呼び出せる `createWarehouse(name)` と `moveWarehouse(sourceName, targetName)` を追加した。3B-03 の `restore_iceberg.py stage` が作る変換結果を、専用バケットへの条件付き PUT、読み戻し、Iceberg REST 登録まで一貫して扱う。

- 対象は `localhost:28181` の Lakekeeper 管理 API（`/management/v1/warehouse`）と Iceberg REST（`/catalog/v1`）、および `localhost:28333` の SeaweedFS S3 API のみ。
- ウェアハウスのストレージプロファイルには既存 `deploy/native/setup-lakekeeper.sh` と同じ内部エンドポイント `http://seaweedfs:8333`、`us-east-1`、パス形式、`s3-compat`、STS 無効を保存する。S3 への実通信は `localhost:28333` に対して行う。
- アクセスキー等は `deploy/native/setup-lakekeeper.sh` と `scripts/stage3b-restore-verify.mjs` にある既存のローカル固定開発値だけを使う。
- 監査の制御台帳や、ユーザーテーブルの参照に含まれない監査用ファイルは移送対象に推測で加えない。必要なら呼び出し側が別扱いする。専用バケットに未参照オブジェクトがあれば `restore_iceberg.py stage` が拒否する。

## 2. 実装仕様

### 2.1 名前と対象の制約

- `createWarehouse` の名前、`moveWarehouse` の移送元・移送先の名前は、いずれも文字列かつ `/^lh3b-[a-z0-9-]+$/` と有効な S3 バケット名（3〜63 文字、先頭・末尾が英数字、小文字英数字とハイフン）に一致しなければ拒否する。先頭の `lh3b-` により、既存の `shirokuma` や他担当の共有資源を対象にできない。
- `sourceName === targetName` は拒否する。`moveWarehouse` は移送元が管理 API 上のウェアハウスとして存在し、`storage-profile.bucket === sourceName` であることも確認する。
- `moveWarehouse` は停止済みの専用移送元を前提とする。停止状態は Lakekeeper 管理 API から判定できないため、関数内では確認せず、呼び出し側が Shirokuma のウェアハウス・実行を停止してから呼ぶ。

### 2.2 `createWarehouse(name)`

1. 名前を検証する。
2. Lakekeeper 管理 API のウェアハウス一覧に同名がなく、S3 のバケットが存在しないことを確認する。どちらかが既存なら、バケットやウェアハウスを変更せず拒否する。
3. 新規バケットを `PUT` で作り、同名の Lakekeeper ウェアハウスを固定のローカル開発プロファイルで作る。
4. 戻り値は `{ name, bucket: name, warehouseId, id }`（`warehouseId` と `id` は同じ Lakekeeper ウェアハウス ID）。
5. バケット作成後にウェアハウス作成が確定しなかった場合だけ、同名ウェアハウスが存在しないことを再確認し、空の新規バケットを削除して元のエラーを返す。既存のバケット・ウェアハウスは削除しない。

### 2.3 `moveWarehouse(sourceName, targetName)`

1. **事前確認**: 名前・別名を検証し、移送元の存在・専用バケット一致・移送元バケットの存在を確認する。移送先ウェアハウスまたは移送先バケットが既存なら、変換も書き込みも行わず拒否する。
2. **正確な参照目録の取得**:
   - 移送元ウェアハウスの全名前空間と全ユーザーテーブルをページング付き Iceberg REST で列挙し、各テーブルの `metadata-location` を取得する。論理名は `<namespace>/tables/<table>` とし、名前空間・テーブル名は `[A-Za-z0-9_]+` の単一セグメントだけを受理する（Shirokuma の `d_<ID>` / `t_<ID>` と `restore_iceberg.py` の形式に一致）。多段・不正形式は具体的な値を含むエラーで拒否する。テーブルが 0 件なら拒否する。
   - 専用移送元バケットの全オブジェクトをページング付き S3 一覧で取得し、安全なキーだけを許可して実ファイルを一時ディレクトリへストリーミングで出力しながら SHA-256 を計算する。現在メタデータオブジェクトの存在と Iceberg v2・正規 UUID も確認する。
   - `source/index.json` に `{bucket, quiescent: true, unsettled: 0, tables, objects}` を書く。未参照オブジェクト、欠落、重複、非対応参照、削除ファイル等は次の Python `stage` が拒否し、黙って持ち込んだり落としたりしない。
3. **変換**: 一時ディレクトリ内で次を実行する。環境は `PATH`・`HOME`・一時ディレクトリ・`UV_OFFLINE=1` 等の最小構成で、秘密や環境ファイルを読み込まない。
   ```text
   uv run --offline --with fastavro==1.14.0 python -B deploy/cloudflare/restore_iceberg.py stage <source> <targetName> <stage>
   ```
4. **変換結果の検証**: `stage/index.json` の `bucket === targetName`、`tables` の論理名集合が移送元と完全一致、`objects` と `stage/objects/` の実ファイル集合・各 SHA-256・サイズが一致することを確認する。`uuids` のキーが移送元テーブルの現行 UUID と完全一致し、値が別の正規 UUID で重複しないことを確認する。変換後の各現行メタデータは新 UUID と対象バケット内の場所を持ち、元バケット URI を含まないことを確認する。これらはすべて移送先作成前に行う。
5. **移送先作成**: `createWarehouse(targetName)` を呼び、新規バケットと同名ウェアハウスを作る。事前確認後に競合して既存化した場合も、ここで上書きせず拒否する。
6. **条件付き PUT と読み戻し**:
   - 移送先バケットが空であることを確認し、`stage/index.json` の全オブジェクトをキー順に `If-None-Match: *`、実サイズの `Content-Length`、変換済み SHA-256 の `x-amz-content-sha256` 付きでストリーミング PUT する。412 は既存オブジェクトの上書き拒否としてエラーにする。
   - 移送先バケットの一覧が計画のキー集合と完全一致することを確認し、全キーを GET で読み戻してサイズと SHA-256 を照合する。
7. **Iceberg REST 登録と照合**:
   - 移送元と同じ論理名前空間を移送先に作成し、各テーブルを `POST /catalog/v1/{prefix}/namespaces/{namespace}/register` に `{name, metadata-location}` で登録する。
   - 移送先の名前空間一覧・各名前空間のテーブル一覧が期待集合と完全一致することを確認する。
   - 各テーブルを読み戻し、`metadata-location` が変換結果の URI と一致し、`metadata.table-uuid` が対応表の新 UUID と一致し、`location` が移送先バケット内であることを確認する。メタデータ全体は、Lakekeeper が空の任意フィールド（`metadata-log`・`snapshot-log`・`statistics`・`partition-statistics`・`properties`・`refs`）を省略したり、スナップショット等の配列順を変えたりするため、空の任意フィールドを除去し `snapshots`・`snapshot-log`・`metadata-log`・`schemas`・`partition-specs`・`sort-orders` を識別子で整列して比較する。実メタデータのバイト列は 6 の読み戻しで変換結果と一致確認済み。
8. **戻り値**: `{ bucket: targetName, tables, uuids }`。`tables` は論理名から移送先のメタデータ URI、`uuids` は移送元の表 UUID から移送先の新しい表 UUID への対応。2 回目の移送では 1 回目の移送先を `sourceName` に渡し、同じ論理名のまま新しい移送先へ UUID がさらに更新される。
9. **元の不変と失敗時**: 移送元への呼び出しは一覧・読み込み・取得だけで、削除・変更・上書きを行わない。一時ディレクトリは成功・失敗とも終了時に削除する。移送先作成後の失敗では新規作成した移送先を自動削除せず、エラーに「移送先が部分的に準備された可能性」を付記する。同じ名前の再試行は既存先拒否になるため、新しい空の専用名を使う。

## 3. 追加・変更ファイル

- `scripts/stage3b-catalog.mjs`（新規）: 上記 2 関数とローカル固定値の処理。
- `scripts/stage3b-catalog.test.mjs`（新規）: 名前検証の単体回帰と、ローカル Lakekeeper/SeaweedFS・既存エンジンバイナリを使う結合回帰。
- `docs/measurements/3b-catalog.md`（新規）: 本仕様と検証記録。

既存差分・計画・共通仕様書・製品コード・`deploy/`・他担当のスクリプトは変更していない。

## 4. ローカル検証記録

### 実行コマンドと結果（すべて `rtk` 前置）

| コマンド | 結果 |
|---|---|
| `rtk node --check scripts/stage3b-catalog.mjs` | 合格（出力なし） |
| `rtk node --check scripts/stage3b-catalog.test.mjs` | 合格（出力なし） |
| `rtk node --test scripts/stage3b-catalog.test.mjs` | 2 件合格・失敗 0（`duration_ms 3985.572`、テスト 1 件目 0.72ms、結合テスト 約 3.82 秒） |
| `rtk git diff --check`（既存差分を含む追跡済み差分）、`rtk grep -n '[[:blank:]]$' scripts/stage3b-catalog.mjs scripts/stage3b-catalog.test.mjs docs/measurements/3b-catalog.md` | 合格（出力なし） |

### 追加した回帰試験

1. **名前検証（ネットワーク非使用）**: `createWarehouse` が空文字・`shirokuma`・`warehouse`・`lh3b-`・大文字混入・末尾ハイフン・63 文字超を拒否し、`moveWarehouse` が不正な移送元・移送先・同一名を拒否することを確認。
2. **専用名の作成と既存拒否**: ランダムな `lh3b-*` で移送元・既存ウェアハウス用・追加の空バケットを作成。同じ名前の `createWarehouse` 再実行を拒否。移送先が既存ウェアハウスの場合とバケットのみ既存の場合の両方で、`moveWarehouse` が書き込み前に拒否し、既存バケットが空のままであることを確認。
3. **実データと共有 CLONE の準備**: 既存エンジンで 2 名前空間に 3 テーブルを作成。うち 1 テーブルは 2 回の INSERT でスナップショット履歴を持ち、別テーブルを `registerTable` 方式の CLONE として共有マニフェスト・Parquet を持たせた。合成の行データのみ。
4. **正確な参照目録**: 別の専用移送元に未参照オブジェクトを 1 個置いた場合、`restore_iceberg.py stage` が `unreferenced or unsupported files` で拒否し、移送先ウェアハウス・バケットが作られず、移送元のバケット内容とテーブルが不変であることを確認。
5. **1 回目移送**: 戻り値のキーが `bucket`・`tables`・`uuids` の 3 つで、移送先バケット名、全論理テーブル、移送元 UUID から新 UUID への単射対応を確認。移送元のバケット全オブジェクトのハッシュとカタログ内容が移送前後で不変であることを確認。移送先のオブジェクトキー集合が移送元と一致し、全 Parquet の SHA-256 が移送元と一致し、各現行メタデータの新 UUID・移送先 location・元バケット URI 非残存を確認。
6. **既存移送先の拒否**: 1 回目成功後、同じ移送先を指定した `moveWarehouse` が拒否し、移送先のバケットハッシュとカタログ内容、移送元の内容が変化しないことを確認。
7. **2 回目移送**: 1 回目の移送先を次の移送元として 2 回目を実行。戻り値の `uuids` のキーが 1 回目の新 UUID 集合と一致し、各テーブルが `元 UUID -> 1 回目 UUID -> 2 回目 UUID` と連鎖して全値が未使用・相異なることを確認。1 回目の移送先と元移送元のバケット・カタログが不変で、2 回目の移送先も同じキー集合・Parquet ハッシュを保持し、メタデータに元・1 回目バケット URI が残らないことを確認。
8. **復元先の実読み出し**: 2 回目の移送先を指定して既存エンジンを起動し、元テーブルの 3 行、CLONE の複製時点 2 行、別テーブルの 1 行を Arrow 結果として取得し、INSERT 内容と一致することを確認。
9. **後始末**: テストが作った専用名だけを、テーブル削除（`purgeRequested=false`）→名前空間削除→ウェアハウス削除→バケット内オブジェクト削除→バケット削除の順で削除し、削除エラー 0 件を確認。既存の `shirokuma` ウェアハウス・`warehouse` バケットと他試験資源には触れていない。一時ディレクトリは終了時に削除され、残存を確認していない。

## 5. 未済・限界

- 本番 Cloudflare・実 R2/Basin Catalog・本番 Iceberg REST・実 IdP・本番請求・外部アクセスは対象外で未実施。ローカルの Lakekeeper/SeaweedFS と固定開発値だけで確認した。
- 移送元の停止状態は Lakekeeper 管理 API では判定できない。呼び出し側が Shirokuma のウェアハウス・実行を停止してから呼ぶ前提であり、停止確認の強制は行っていない。
- 監査は別扱いであり、ユーザーテーブルの参照に含まれない監査ファイルを推測して移送しない。専用バケットに未参照オブジェクトがある場合は拒否する。
- 移送先作成後に失敗した場合、その移送先は自動削除しない（元環境は不変）。呼び出し側は新しい空の専用名で再試行する。
- 名前空間・テーブル名は `[A-Za-z0-9_]+` の単一セグメントに限定する。`restore_iceberg.py stage` の形式に合わせた制約であり、多段・特殊文字は明示エラーで拒否する。
- オブジェクトのダウンロード・PUT・読み戻しはストリーミングで扱うが、大容量・多数テーブルでの実時間・メモリ・転送時間の測定は行っていない。3B-04 の本番相当の大容量移送は別途確認が必要。
- 完了判定は Codex 担当。既存差分・計画・共通仕様書・依存は変更していない。
