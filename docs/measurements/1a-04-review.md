# 1A-04 完了レビュー

| 項目 | 内容 |
|---|---|
| 計画 | [段階1の1A-04](../plans/stage-1.md#1a-04の進め方) 全6ステップ |
| 日時 | 2026-12-12 12時台（UTC） |
| 版 | main `5b37875`（#102）、DataFusion 54.2.0、iceberg-rust 0.11.0、Wrangler 4.168.0 |
| 環境 | ローカルの Wrangler dev とネイティブ版（Node）、Lakekeeper、Colima shirokumalh（aarch64、4 CPU、8 GiB） |
| 条件 | 機能と障害復旧の試験。並行試験は各条件1回で決着と副作用を確認。本番性能は評価していない。 |

**判定は保留。** ステップ4の管理者向け表示に欠落がある。列変更が結果不明でも、管理者が未決着の操作はないと誤認し得る。今回再現したのは経過時間の表示漏れで、二重コミットや隔離の解除は観測していない。

## 完了条件との照合

| ステップ | 判定 | 確認したこと |
|---|---|---|
| 1 SELECTと最初の結果 | 適合 | [SQL契約試験](../../tests/contracts/edge.test.ts)で同じ順序指定のSELECTを2回実行。異なるクエリIDとArrow IPCの列名・型・行を確認。 |
| 2 ページングと再認可 | 適合 | 同試験で100万行を順に照合し、全ページ合計の上限、権限取消後・他人の取得拒否を確認。時刻依存の保護では初回の複数バッチ、切断後の再取得拒否、期限後の初回取得拒否を分けて確認。1Aで保存するのはページングを明示したSELECTだけ。 |
| 3 実行の制御と表示 | 適合 | 同試験で本人・OPERATE保有者の中断と権限のない利用者の拒否、QUERY_TAG、EXPLAINのTEXTとJSON、日時・バイナリ形式、TZとLTZの表示を確認。 |
| 4 操作台帳と決着 | 要修正 | [両環境の復旧試験](../../scripts/contracts-recovery.py)で送信前停止、他の書き手による要件失効、空のフェンス、再照合とDMLの隔離量・経過時間を確認。列変更だけが残った場合の経過時間は下記のとおり不適合。 |
| 5 書き込みSQL | 適合（対応文） | [書き込み契約試験](../../apps/edge/test/insert-contract/)でINSERT（VALUES・SELECT）、単表UPDATE・DELETE、TRUNCATE、CREATE TABLE（LIKE・CTASを含む）の同一ID再送と決着を確認。CTASの主ロール所有、行アクセスポリシー付き表でのTRUNCATE拒否、[物理行IDの照合](../../scripts/contracts-row-ids.py)を含む。初回応答喪失時の再送保証には、初回から同じ操作IDをクライアントが指定する。 |
| 6 列変更 | 適合 | [列変更試験](../../apps/edge/test/insert-contract/columns.mjs)で非表示のNULLを含む既存行、空表、競合書き込み、制約適用後のINSERT・UPDATEを確認。公開前の旧定義での読み取り、書き込み停止、権限回復後の再照合・再公開、後続の列変更と同名列のfield IDも確認。 |

## 未決着時間の再現と再判定条件

[仕様書 §3.6.6](../spec/snowflake-compat.md) は最古の結果不明操作の受付からの秒数を求め、対象がない場合だけNULLを返す。[SHOW LIMITSの実装](../../crates/adapters/cloudflare/src/account.rs) は `data_intents` のキーからしか受付時刻を引かない。列変更、CREATE、CTASの別管理の記録はこの走査に含まれない。保護バイト数が0でも未決着時間は存在し得る。

1. [Edgeのテスト用環境](../../apps/edge/test/harness.ts)で管理者の標準設定を作る。物理層の `alterColumns` はprepareだけ通常実行し、その後は応答喪失を模した例外を投げる。
2. UUIDv7の操作IDを付け、`POST /v1/sql` で `ALTER TABLE sales.raw.orders ADD COLUMN extra BIGINT` を実行。`OPERATION_OUTCOME_UNKNOWN` の後にアカウントを再起動する。
3. `SHOW OPERATIONS ID = '<操作ID>'` は `UNKNOWN`。一方、`SHOW LIMITS` は `oldest_unsettled_operation` の使用値にNULLを返した。受付直後なら0秒が正しい。これは一時的な追加試験での再現で、両環境の既存契約試験にはこの組合せがない。

次の修正PRでは次のすべてを満たし、判定を更新する。

- 上記の再現を回帰試験として残す。DML、CREATE、CTAS、列変更の各経路で結果不明の操作を拾う。既存の処理中の扱いを確認し、物理変更が確定済みの `CHANGED_UNPUBLISHED` と `UNKNOWN` の違いをテストに明記する。
- 時計を固定し、複数種の操作が残るときに最古の受付からの秒数、最古の決着後は次の対象、全件決着後はNULLになることを確認する。再送・再起動で受付時刻を更新しない。隔離バイト数と権限境界を維持する。
- Wranglerとネイティブの双方で、障害注入後の再起動、管理者による再照合の前後で台帳と両指標を照合する。既存の契約試験と並行復旧試験も再実行する。

## 検証記録

- `bash scripts/contracts.sh` 成功。WranglerとネイティブでSQL 404、OIDC 19、管理者19ステップがそれぞれ一致。再起動を伴う復旧・物理データ検査を含む。
- `pnpm --dir apps/edge exec vitest run test/operations.test.ts test/result-pages.test.ts test/result.test.ts` は11件成功。
- `cargo test --locked -p shirokuma-core --test operation` は29件成功。`cargo test --locked -p shirokuma-engine --test recovery --test recovery_resend` は20件と15件成功。通常は除外する試験データ出力1件は契約試験から実行。
- ローカルのカタログ設定を読み込み、`SHIROKUMA_RECOVERY_BENCH=1 cargo test --locked -p shirokuma-engine --test recovery_resend recovery_alongside_normal_writers -- --nocapture` で[並行試験](../../crates/engine/tests/recovery_resend.rs)を別途有効化。冪等キーによる再送の結果は以下のとおり。書き手は4並列で各15回、復旧なしの基準は成功18・競合42。

| 送信前停止からの復旧 | 復旧10件の最終状態 | 通常書き込みの成功／競合 | 余分なコミット | 復旧後の隔離量 |
|---|---|---|---|---|
| A 単独 | 成立10 | — | 0 | 0 B |
| B 別表に書き込み | 成立10 | 15／45 | 0 | 0 B |
| C 同じ表に書き込み | 要件失効で不成立10 | 15／45 | 0 | 0 B |

Cの不成立は、別の書き手が表を更新し、元の要求がもう成立しないと判明した結果。Basinの409は模擬応答で、未適用の証明がなければ結果不明のままとする。実サービスでの拒否の立証、仕様書 §3.6.8 の後続段階の機能を含む全項目、管理画面の受け入れは今回の判定に含めない。
