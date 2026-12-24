# 2-09 テーブルの拡充

2026-12-24（日本時間）。基点 `650f7b6` に 2-09 の変更を加え、Workers（wrangler dev）とネイティブ版（Node）からローカルの Rust エンジン、Lakekeeper、SeaweedFS に接続した。[段階2の計画](../plans/stage-2.md) と [互換仕様 §9.6](../spec/snowflake-compat.md#96-テーブル) に基づく。

## 受け入れ条件

| 条件 | 結果 |
|---|---|
| コンパクション後の Time Travel と CLONE | 両環境で合格。2 回の INSERT 後に 2 件目の直前を複製した。元表の COMPACT 後、AT は 8・9、BEFORE と複製先は 8。元表の保持を 0 日にして DROP、回収処理後も複製先で 8 を読めた。別の表で通常の CLONE、保守後の追記、保守前の 2 時点の読み直しも確認した。 |
| 検討項目の結論を仕様書に記録 | 合格。§9.6 で TEMPORARY と TRANSIENT、§4.5 でデータベースロールを見送り、再検討の条件を明記した。複数テーブルへの INSERT ALL・FIRST は原子的な公開ができるまで §9 の対象外のまま。 |

## 物理データと復旧の確認

- 変更前のローカル版は 3 文とも拒否した。変更後は空表でも各保守操作がスナップショットを 1 件追加し、同じ操作 ID の再送では件数が変わらない。[保守の契約試験](../../apps/edge/test/maintenance-contract.mjs) では結果キャッシュを無効にして過去版、CLONE、Stream、行アクセス・マスキングを確認した。
- ネイティブ版で別途、Iceberg REST のメタデータと新しい Parquet を照合した。2 回に分けて `(4,c), (2,b)` と `(NULL,d), (2,a)` を格納し、`CLUSTER BY (K,V)` を実行。既定のソート順 ID が 0 から 1 に変わり、field ID 1・2 とも identity、昇順、NULL 先頭。DuckDB で新しい 1 ファイルをソートせずに読むと `(NULL,d), (2,a), (2,b), (4,c)` だった。
- 追加の 2 ファイルも指定順で書かれ、COMPACT の summary は `replace`、`deleted-data-files=3`、`added-data-files=1`。新しい 1 ファイルに全 8 行が指定順にあり、旧ファイルはオブジェクトストレージ上に残っていた。キー変更・列改名後も正しい列で整列し、キー解除は既定順 ID を 0 に戻した。
- 全表をメモリに集めていた初版を見直し、推定 64 MiB 単位で書き出すよう変更した。境界試験では 64 KiB の文字列を 1,152 行に格納した（文字列の合計 72 MiB、圧縮前）。CLUSTER BY で 18 ファイルが 2 ファイルになり、続く COMPACT も 2 ファイルを出力した。各操作で新規スナップショットは 1 件、各ファイルは昇順で 960 行と 192 行。両ファイルを合わせてキー 0〜1,151 に欠落・重複がなく、文字列は計 75,497,472 バイト。プロセスの最大メモリ使用量は測定していない。
- ネイティブ版で 3 文それぞれのコミット成功直後の応答を一度失わせた。最初の結果は `OPERATION_OUTCOME_UNKNOWN`。同じ操作 ID で 2 回再送し、スナップショットの増分は初回を含め 1 件ずつ。別の SQL に同じ ID を使うと `OPERATION_ID_CONFLICT` になった。
- 版の確認応答を保留して別の INSERT を先に確定させた。古い版で開始した CLUSTER BY と COMPACT はそれぞれ `CATALOG_VERSION_CHANGED`。いずれも増えたスナップショットは INSERT の 1 件だけで、追記した行と既定のソート順を維持した。
- SELECT・INSERT・TRUNCATE を持つ非所有者は 3 文とも拒否された。非表示行、マスク前の値、VARIANT の JSON null と整数 `9007199254740993` の保持を確認した。追記専用 Stream は追記した行だけを返した。保守直前のキャッシュ HIT は保守後に再利用されず、次の同一照会で再び HIT した。保守前の WAP 候補の公開は競合し、破棄できた。
- 列追加後のキーを使い、列追加前の CLONE と現在の CLONE の両方へ追記し、それぞれ COMPACT した。元表の MERGE・DELETE 後と INSERT OVERWRITE 後にも COMPACT し、各時点の全行を照合した。

## 再実行の記録

| 実行 | 結果 |
|---|---|
| `cargo fmt --all -- --check`、`cargo clippy --offline --workspace --all-targets -- -D warnings`、`git diff --check` | 合格 |
| `source deploy/native/env.sh` 後に `cargo test --offline --workspace` | 650 件合格、7 件 ignored。ドキュメントテストまで完走 |
| `cargo test --offline -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1` | 310 件合格、1 件 ignored |
| `pnpm typecheck`、`pnpm test` | 型検査合格、413 件合格、10 件スキップ、1 件 TODO。スキップのうち契約試験 7 件は両環境で別途実行 |
| `bash scripts/gc-contracts.sh` | Workers とネイティブ版の両方で、期限切れ、回収、WAP、保守に合格。[履歴付きの CLONE](../../apps/edge/test/historical-clone.mjs) の保守試験はローカルだけで有効化 |
| `LH_TEST=clone`、`LH_TEST=metadata`、`LH_TEST=merge` で順に `bash scripts/gc-contracts.sh` | 両環境で合格。分割書き込みへの変更前に実施。変更後に上記の保守試験とネイティブ版での個別検証を再実行 |
| `LH_TEST=copy bash scripts/stage-contracts.sh` | 両環境で COPY、VARIANT、マスキング、権限、再送と復旧に合格 |
| `SHIROKUMA_GC_PREBUILT=1 bash scripts/contracts.sh` | 両環境で通常 542、OIDC 19、管理者 19 ステップが一致。復旧、MCP、タグ・履歴、[COMPACT の応答喪失を含む Stream](../../apps/edge/test/stream-contract.mjs)、Task の再起動、Resource Monitor も合格 |

初回の試験で、キー列の削除拒否を 4xx と仮定した期待値を既存 API の 501・`FEATURE_NOT_SUPPORTED` に修正した。並行実行で既存の実行時間制限試験が一度タイムアウトしたため、同ファイルを単独で 24 件、続いて全体を再実行して合格した。macOS のデバッグビルドで既存の `__eh_frame` サイズ警告が出た。

## 検証範囲

Cloudflare 本番、R2 Data Catalog での実行、大規模データの負荷測定、手動の画面受け入れは今回の判定に含めていない。段階 2 全体の出口は別途判定する。
