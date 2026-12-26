# 3C 高精度十進数（NUMBER(38,10)）の往復修正

| 項目 | 内容 |
|---|---|
| 計画 | [段階3 の 3C ローカル](../plans/stage-3.md#L93-L111) |
| 日時 | 2026-12-26 |
| 環境 | macOS（ローカル、外部サービス・本番・資格情報なし） |
| 条件 | `NUMBER(38,10)` の30桁値 `12345678901234567890.1234567890` を小さい値へ差し替えず、文字列の `CAST` と数値リテラルの両方で往復を確認。既存差分は保全 |
| 変更範囲 | `crates/engine` の式変換・型変換・DML と専用試験、本書のみ。`pinned.rs`・`policy.rs`・`lib.rs`・`access.rs`・`scan_pruning`・Cargo・ハーネス・他担当試験は未変更 |

## 事象と原因

`scripts/stage3c-live.mjs` の `TYPES` 表は `DEC_VALUE NUMBER(38,10)` を持ち、指定値は `12345678901234567890.1234567890` である。この表へ次の両経路で挿入すると、SELECT の生 Arrow 結果が `12345678901234567787.7719597056` になっていた。

- `INSERT ... VALUES (1, CAST('12345678901234567890.1234567890' AS NUMBER(38,10)), ...)`
- `INSERT ... VALUES (1, 12345678901234567890.1234567890, ...)`

ローカルで再現した原因は次のとおり。

1. DataFusion の SQL パーサ既定値 `parse_float_as_decimal = false` により、小数を含む数値リテラルが `Float64` に変換されてから `NUMBER(38,10)` へキャストされ、二進浮動小数点の桁落ちが入る。再現時は `SELECT 12345678901234567890.1234567890` が `Float64` の `1.2345678901234567e19` になっていた。
2. Snowflake 方言の `CAST(... AS NUMBER(38,10))` は DataFusion の型解決で `Custom(NUMBER, ...)` となり、`Unsupported SQL type NUMBER(38, 10)`（`FEATURE_NOT_SUPPORTED`）になっていた。`DEC` も同様に未対応だった。
3. Arrow の十進数あふれメッセージ `... is too large/too small to store in a Decimal...` が `INTERNAL_ERROR` に分類され、`NUMERIC_VALUE_OUT_OF_RANGE` になっていなかった。
4. 数値リテラルを十進数として読むようにすると、`TO_JSON(1.5)` の入力が `Decimal128` になり、`TO_JSON does not support Decimal128(2, 1)` で既存契約が壊れた。

## 修正内容

- `crates/engine/src/engine.rs`
  - `base_session` で `sql_parser.parse_float_as_decimal = true` を設定し、数値リテラルを浮動小数点へ変換せず十進数として保持する。
  - `SnowflakeTypePlanner` をセッションの型プランナーへ登録する。これにより、直接セッション・エンジン文・ビュー・ポリシー・MERGE の式計画のいずれでも `NUMBER` などの型が解決される。
- `crates/engine/src/numeric.rs`
  - `NUMBER` / `DECIMAL` / `NUMERIC` / `DEC` を `DECIMAL128(p, s)` へ解決する `SnowflakeTypePlanner` を追加。既定は `(38,0)`、精度・スケールは `0 < p <= 38` と `0 <= s <= p` を検査し、不正なら `SYNTAX_ERROR` とする。
- `crates/engine/src/error.rs`
  - Arrow の十進数範囲違反メッセージ（`too large to store in a decimal` / `too small to store in a decimal`）を `NUMERIC_VALUE_OUT_OF_RANGE` として扱う。
- `crates/engine/src/variant.rs`
  - `TO_JSON` が十進数（`Decimal32/64/128/256`）を桁を保った JSON 数値文字列へ変換するようにした。
- `crates/engine/tests/numeric.rs`
  - 30桁正負値の文字列 `CAST`（`NUMBER` / `DECIMAL` / `NUMERIC`）と数値リテラル直接、`NUMBER` 等の既定 `(38,0)`、`NUMBER(38,10)` の正負最大値・最小桁 `0.0000000001`、範囲外、不正な精度・スケールの回帰試験を追加。
- `crates/engine/src/engine.rs` の専用単体試験
  - メモリ内 Iceberg 表へ実際の `prepare_insert` 経路でリテラル・`CAST(... AS NUMBER(38,10))`・負数・正負最大値を書き込み、コミット本文の更新を適用して `PinnedTable` と実セッションから `SELECT ID, DEC_VALUE` を実行し、生 Arrow の `Decimal128(38,10)` 値が6行とも一致することを確認。
  - リテラルと文字列 `CAST` の正負あふれが `NUMERIC_VALUE_OUT_OF_RANGE` になることを確認。

## ローカル検証

すべて `cargo --offline` で実行し、終了コード 0。

| コマンド | 結果 |
|---|---|
| `rtk cargo test --offline -p shirokuma-engine --test numeric decimal_` | 5 passed（対象回帰試験5件）、終了コード 0 |
| `rtk cargo test --offline -p shirokuma-engine --test numeric` | 13 passed（既存数値契約を含む全件）、終了コード 0 |
| `rtk cargo test --offline -p shirokuma-engine --lib decimal_insert` | 2 passed（DML 往復・あふれの専用試験）、終了コード 0 |
| `rtk cargo test --offline -p shirokuma-engine --lib` | 183 passed（エンジン単体全件）、終了コード 0 |
| `rtk cargo test --offline -p shirokuma-engine --tests` | 342 passed・5 ignored（15 suites、既存の無視指定のまま。テスト緩和なし）、終了コード 0 |

検証した契約:

- `12345678901234567890.1234567890` のリテラル直接と `CAST('...' AS NUMBER(38,10))` の両方が `Decimal128(38,10)` の非スケール値 `123456789012345678901234567890` で一致。
- 負値 `-12345678901234567890.1234567890` も両経路で一致。
- 境界 `9999999999999999999999999999.9999999999`（正負）と `0.0000000001`（正負）が一致。
- 範囲外 `10000000000000000000000000000.0000000000`（正負、リテラル・CAST 双方）が `NUMERIC_VALUE_OUT_OF_RANGE`。不正な `NUMBER` 精度・スケールが `SYNTAX_ERROR`。
- DML の `INSERT` 実経路から `SELECT` の生 Arrow まで往復し、値が保持されること。
- 既存の `TO_JSON(1.5)` を含むエンジン単体全183件が成功。

## 最終レビュー修正（整形のみ）

- `crates/engine/src/engine.rs`、`crates/engine/src/numeric.rs`、`crates/engine/tests/numeric.rs` の担当分を rustfmt に合わせて整形した。既存差分は保全し、機能変更はない。
- `rtk cargo fmt --all -- --check`: 成功、終了コード 0。
- `rtk git diff --check`: 成功、終了コード 0。
- 監督側で再ビルド・長時間試験を実施中のため、本修正では再ビルド・試験の再実行は行っていない（直前の試験結果は上記のとおり）。

## 未済・保留

- 実サーバー（ネイティブ・Workers 両エッジ）での通し照合とハーネス更新は利用者が実施する。本担当では実サーバー・外部サービス・本番を使用していない。
- `scripts/stage3c-live.mjs` と `scripts/stage3c-live.sh`、`docs/measurements/3c-live.md` は担当範囲外のため変更していない。
- Cloudflare・本番・性能測定は対象外。

## 変更ファイル

- `crates/engine/src/engine.rs`
- `crates/engine/src/numeric.rs`
- `crates/engine/src/error.rs`
- `crates/engine/src/variant.rs`
- `crates/engine/tests/numeric.rs`
- `docs/measurements/3c-decimal.md`
