# 03 ネイティブ版エンジンの最小クエリ

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画03 |
| 日時 | 2026-11-29 |
| 版 | ブランチ `feat/stage0-03-native-engine`。DataFusion 54.2.0、iceberg-rust 0.11.0（`iceberg`・`iceberg-catalog-rest`・`iceberg-datafusion`・`iceberg-storage-opendal`）、Arrow 58.4、axum 0.8。Lakekeeper v0.15.1、SeaweedFS 4.55、PostgreSQL 17 |
| 環境 | ローカル。Colimaのプロファイル `shirokumalh` 上の `deploy/native/compose.yaml`。性能は測っていない（受け入れ条件の確認だけ） |

## 受け入れ条件

すべて合格。`crates/engine/tests/catalog.rs`・`crates/engine/tests/numeric.rs`・`crates/server/tests/http.rs` で確かめた。

| 条件 | 結果 | テスト |
|---|---|---|
| 空の環境から `CREATE TABLE` → `INSERT` → `SELECT` が通り、結果をArrow IPCで取得できる | 合格 | `http.rs` |
| エンジンを再起動しても、Iceberg経由で同じ結果を読める | 合格（サーバーを止め、別のサーバーで読む） | `http.rs`、`catalog.rs` |
| 実行中に別のコミットが入っても、文の結果が開始時のスナップショットのものになる | 合格（固定した後にコミットを入れて実行） | `catalog.rs` |
| データを書かずに列だけを改名したとき、開始済みの文は古い定義で、次の文は新しい定義で完了する | 合格（スナップショットは変わらず、schema IDだけが変わる） | `catalog.rs` |
| 整数のあふれがエラーになり、`SUM(整数)` が `decimal(38,0)` を返す | 合格 | `numeric.rs`、`http.rs` |

## 確かめたこと

### Lakekeeperの冪等キー

- `GET /v1/config` は `idempotency-key-lifetime: PT30M` を広告する。
- 同じ `Idempotency-Key` で同じコミットを2回送ると、どちらも `200`。
- 同じキーで**本文の違う**コミットを送っても `200` で、本文には元の結果が返り、後の本文は適用されない（キーだけで照合し、本文の違いを検出しない）。台帳は同じ操作IDで違う要求を送らないことを守る必要がある（計画05bの材料）。
- iceberg-rust 0.11 のRESTクライアントには、要求ごとに冪等キーを渡す手段がない（`header.*` はカタログ全体の固定のヘッダー）。そのため、メタデータだけのコミット（列の改名と証跡のプロパティ）は、`crates/engine/src/rest.rs` で組み立てて送る。データのコミット（append）は iceberg-rust のトランザクションを使い、まだキーを付けていない（計画05aで、キー付きのコミットに置き換える）。
- キーは操作ID（UUIDv7）の下位ビットに子要求IDを混ぜた値（UUIDの形と版のビットを保つ）。

### 作成の応答の喪失と証跡

- 作成の要求のテーブルのプロパティに `shirokuma.op.<操作ID>.<子要求ID>` を入れると、応答を受け取らなくても、物理名と印でテーブルを見つけられる。別の操作の印では見つからない。
- appendのコミットは、スナップショットのsummaryに `shirokuma.op.<操作ID>.<子要求ID>` を書く。列の改名は、同じコミットでテーブルのプロパティに書く（仕様書 §3.6.3）。

### 固定して読むテーブルプロバイダ

- `iceberg-datafusion` の `IcebergStaticTableProvider` はスナップショットを固定できるが、列の名前もスナップショットのスキーマで決まる。そこで `PinnedTable`（`crates/engine/src/pinned.rs`）を作り、列の名前と型は固定したschema IDのスキーマで決め、データはスナップショットから field ID で読む。後から追加した列はNULLになる。
- DataFusionは、論理プランと物理プランのスキーマのメタデータが違うとエラーにする。`PARQUET:field_id` を両方に付けて揃えた。

### 数値演算の規則（仕様書 §10.2）

- **DataFusionは既定で整数のあふれを折り返す**（`i64::MAX + 1` が負の値になる）。`enable_ansi_mode` はSpark互換の関数にしか効かない。そこで解析規則（`crates/engine/src/numeric.rs`）で、整数の `+`・`-`・`*` をArrowのchecked演算の関数に置き換えた。
- `SUM(整数)` は引数を `decimal(38,0)` にする。`AVG(整数)` は引数を `decimal(34,2)` にする（DataFusionの `AVG(decimal(p,s))` は `decimal(p+4,s+4)` を返すので、結果がちょうど `decimal(38,6)` になる。外側の型変換が要らないので、ウィンドウ関数でも同じ形で使える）。整数の `/` は `decimal(38,6)`。グループ化の式、`VALUES`、ウィンドウ関数にも同じ規則を当てる。解析規則はDataFusionの型の強制より前に置く（後に置くと、`AVG` の引数が先に浮動小数点にされる）。書き換えた式は元の名前の別名を付ける。
- 整数と `NUMBER(p,s)` の混在で整数を `NUMBER(19,0)` とみなす規則は、DataFusionの既定（`decimal(20,0)` とみなす）のままで、まだ入れていない（結果の精度が1桁違うだけで、値は同じ）。計画04で必要なら入れる。

## iceberg-rust 0.11 の対応状況（DMLとv3）

| 項目 | 状況 | 影響 |
|---|---|---|
| append（`fast_append`） | あり。summaryにプロパティを書ける | INSERTに使う |
| データファイルの入れ替え（overwrite・replace） | **なし**。トランザクションの操作は append、スキーマの追加と削除、プロパティなどだけ | **計画05aの危険要因**。Copy-on-Writeの `DELETE`・`UPDATE` には、削除するファイルと追加するファイルを1つのスナップショットにするコミットが要る。iceberg-rustに足すか、自前でマニフェストを書いてRESTでコミットする |
| 列の改名 | なし（`UpdateSchemaAction` は追加と削除だけ） | 自前のRESTのコミットで対応した |
| 削除ファイルの読み込み | 位置削除・等値削除の両方を適用する | 計画05aの「削除済みの行が復活しない」に使える |
| 削除ファイルの書き込み | 等値削除のwriterだけ（位置削除のwriterはない） | Copy-on-Writeでは使わない |
| 要求ごとの冪等キー | なし | 自前のRESTで送る |
| Iceberg v3 | メタデータの読み書きと版の引き上げはある。Lakekeeperは v1〜v3 を許し、既定はv2 | 段階0ではv2で作る |

## 計画との違い

- **S3への接続**: 計画では `object_store` を使うとしたが、iceberg-rust 0.11 のファイルの読み書きは `iceberg-storage-opendal`（OpenDAL）を通る。エンジンはDataFusionのオブジェクトストアを使わないので、`object_store` には依存していない。ステージの読み書き（段階1B）で必要になれば加える。
- **識別子の正規化**: エンジンは識別子を書いたまま扱う（DataFusionの小文字化を止めた）。引用符なしを大文字にする正規化（仕様書 §3.4）は計画11の `crates/sql` で入れる。
- **束縛**: エンジンは論理名の正本を持たず、文ごとに「論理名 → 物理名（と固定する版）」を受け取る。制御プレーンとの接続は計画07・09。

## 再現の手順

```bash
export DOCKER_HOST="unix://$HOME/.colima/shirokumalh/docker.sock"
deploy/native/up.sh
source deploy/native/env.sh
cargo test -p shirokuma-engine -p shirokuma-server
docker compose -f deploy/native/compose.yaml down -v
```
