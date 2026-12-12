# 1A-05 テーブルの変更とスキーマ進化の完了レビュー

| 項目 | 内容 |
|---|---|
| 計画 | [段階1の1A-05](../plans/stage-1.md#1a-05の完了確認)、[仕様書 §7.1・§9.6・§10.1](../spec/snowflake-compat.md) |
| 日時 | 2026-12-12 13時台（UTC） |
| 版 | 行ID・列変更・文字数検査 `1dd8007`、キー情報 `09dccba`。DataFusion 54.2.0、iceberg-rust 0.11.0、Wrangler 4.168.0 |
| 環境 | ローカルの Wrangler dev とネイティブ版（Node）、Lakekeeper、Colima shirokumalh（aarch64、4 CPU、8 GiB） |
| 条件 | 機能・復旧試験。テスト用の表でプロセスを停止し、再起動後にSQLの応答とIcebergの記録を比較。本番性能の測定は対象外。 |

**判定は完了。** 両ターゲットで次の条件を確認した。

## 完了条件と結果

| 条件 | 検証結果 |
|---|---|
| 変更前に書いた行を読める | [列変更試験](../../apps/edge/test/insert-contract/columns.mjs)で、未公開時の旧定義と再照合後の定義で同じ行を読んだ。追加列はNULL、改名後は旧値、削除して同名で再追加した列はNULL。権限喪失後の再公開も含む。 |
| 論理型と制約が一致する | 各段階の `DESCRIBE TABLE` で列名・型・NULL可否を照合。`NUMBER(10,2)` から `NUMBER(12,2)` への拡大後も5.25を保持。物理型が変わらない `VARCHAR(3)` から `VARCHAR(5)` への拡大でも再起動・再照合後に5文字の書き込みが成功した。 |
| 超過する書き込みを拒否する | `INSERT … VALUES` の複数行中の1件、`INSERT … SELECT`、`UPDATE` を操作IDあり・なしで試し、いずれも `POLICY_VIOLATION` で既存行だけが残った。追加・改名した `CHAR(1)` に「🐻」は入り「🐻雪」は拒否された。 |
| 行IDを採番し、書き直しで維持する | [物理検査](../../crates/engine/tests/dml/row_ids.rs)でコミット送信直後の停止から復旧し、100行中30行を更新した表は全100行の元のUUIDv7を維持。30行を削除した表は残る70行のIDを維持。各コミットは1回。列変更では元のParquetファイルと行IDを維持した。 |
| 既存v2表を暗黙に移行しない | [テスト用の旧形式](../../apps/edge/test/insert-contract/driver.ts)を用意し、[カタログの直接照合](../../scripts/contracts-row-ids.py)で更新・削除後も内部列のfield IDプロパティが追加されないことを確認した。 |
| キーを情報として保持する | [キーの契約試験](../../apps/edge/test/insert-contract/keys.mjs)で重複行・参照先にない値の挿入が成功。再起動後も改名した主キー列・追加した一意列の表示を維持。複合キーの一部を削除して同名列を再追加してもキーは復活しなかった。[制御プレーン試験](../../crates/sql/tests/control.rs)で外部キーの参照名と列順も照合した。 |

## 再現と互換性

- ローカルの依存サービス起動後、`bash scripts/contracts.sh` を実行。SQL 404、OIDC 19、管理者19ステップの比較に加え、上記の障害復旧・物理検査を実施した。
- `deploy/native/env.sh` を読み込んで `cargo test --locked -p shirokuma-engine --test dml` を実行。直接実行するDMLでもファイルを置換した後の各IDを確認した。18件成功。通常除外の3件のうち物理検査は契約試験から別途呼び出す。残る2件は行ID方式の比較用。
- `cargo test --locked -p shirokuma-core -p shirokuma-contracts -p shirokuma-sql -p shirokuma-adapters-cloudflare` で251件成功（時間計測1件は対象外）。[再生試験](../../crates/adapters/cloudflare/tests/replica.rs)を含む。書き込み先の文字数上限は受付時に列のfield IDに対応付け、保存した入力計画を変更せずに実行時に渡す。旧ログで読み飛ばした制約は遡って付けない。

既存表への行IDの一括付与は行っていない。有効化には仕様書 §7.1 の表単位の移行・復旧が別途必要。Time Travelの時点指定、CLONE、COPY INTO、TABLE_CONSTRAINTSは1Bで検証する。
