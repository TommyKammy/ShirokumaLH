# 2-01 Stream のローカル検証

2026-12-22（日本時間）。[実装計画](../plans/stage-2.md) の 2-01 と [互換仕様 §9.13.1](../spec/snowflake-compat.md#9131-stream-の契約2-01) を対象とした。Workers は `wrangler dev`、ネイティブ版は Node で起動し、ローカルの Rust エンジン、Lakekeeper、SeaweedFS、PostgreSQL を使用した。Cloudflare 本番での計測は含まない。

## 判定

**2-01 の受け入れ条件 5 項目はローカルで合格。** 次の 2-02 Task は同じ予約・照合の規則を使う。

| 条件 | 確認結果 |
|---|---|
| 挿入・更新・削除 | 重複値を別の行 ID として扱い、更新前後の 2 行で同じ ID を確認。挿入後に削除した行は通常版では消え、APPEND_ONLY では挿入時の値が残る。 |
| 消費位置 | SELECT と SYSTEM$STREAM_HAS_DATA では進まない。INSERT の成立後だけ進み、WHERE FALSE でも区間を消費する。失敗時は再度読み取れる。 |
| 履歴の保持 | 通常保持 0 日でも延長期間内は複数回の GC を経て読み取れる。上限 0 日では必要な版の回収後に読み取りを拒否。複数の Stream の保護、消費後の回収、Time Travel 期間の非延長も確認。 |
| 再配置だけの差分 | 行 ID と値を保つファイル書き換えを使って検証。独立試験で `UPDATE SRC SET N=N` により TABLE_SNAPSHOTS が 1 件から 2 件に増え、通常版・APPEND_ONLY とも差分 0 行。外部カタログの自動コンパクションは起動していない。 |
| 同一区間の競合 | 異なる操作 ID と出力先を使い、エンジンでの照会を同期した。2 表の合計は 1 行。出力後の応答喪失、遅延した計画、未送信の照合でも重複適用なし。 |

制限付きロールでは元表の SELECT 剥奪後に読み取りを拒否した。行ポリシーで片方しか見えない更新は単独の挿入または削除となり、マスク後の値だけで絞り込めた。マッピング表の指定地域を west から east に変えると、消費前の同じ区間から以前の east 行だけが削除として返った。

## 動作の確認

- [両エッジの契約試験](../../apps/edge/test/stream-contract.mjs) は通常の SELECT、INSERT ... SELECT、期限切れ処理を実行する。実行コマンドは `LH_TEST=stream bash scripts/gc-contracts.sh`。段階1までの比較試験を含める場合は `bash scripts/contracts.sh`。
- [エンジン試験](../../crates/engine/tests/stream.rs) は実際の Iceberg 表とコミットの summary を照合する。[コアの予約試験](../../crates/core/tests/stream.rs) と [台帳の再生試験](../../crates/adapters/cloudflare/tests/replica.rs) では、送信前の停止や遅延した操作の順序も固定して確かめる。ローカル依存を起動し、`source deploy/native/env.sh` を実行してから `cargo test --workspace` で検証する。

### 修正後の再実行結果

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`pnpm typecheck` | 成功 |
| `cargo test --workspace` | 458 件合格、7 件 ignored |
| `cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1` | 236 件合格、1 件 ignored |
| `pnpm test` | 378 件合格、10 件 skipped、1 件 todo。skipped のうち 7 件は次の契約試験で各環境に対して実行。 |
| `bash scripts/contracts.sh` | 通常 530 ステップ、OIDC 19、管理者 19 が両環境で一致。復旧、INSERT、Stream の試験も成功。 |

macOS のリンク時に、デバッグビルドの `__eh_frame` が大きく例外処理性能に影響し得るという警告が出た。ビルドと試験は完了した。

## レビューで再現した問題と再試験

1. 通常の Stream だけを作った表で、通常保持を 0 日、延長上限を既定の 14 日にした。2 回に分けて ID 5 と 6 を追加した後、回収前は 2 行、回収後は両環境とも `TIME_TRAVEL_DATA_NOT_AVAILABLE` だった。起点だけを保護し、中間スナップショットを失っていた。修正後は読み取りに必要な親の連鎖を保護する。同じ SQL で回収後も両環境で 5 と 6 が返った。空表を起点にしたケースも回帰試験に含めた。
2. 開発用 SQL 経路では、消費済み位置が計画から予約までに変わる場合の比較が不足していた。予約時にコアで起点を比較するよう統一した。古い計画の応答を意図的に遅らせ、先行消費後に古い計画が拒否されることを確認する。
3. CREATE の準備後や消費の予約後、送信前に停止すると予約が残り得た。管理者の照合で未送信を立証した場合だけ名前・区間・借用を解放する。台帳再生後も、確定済みの失敗を遅延要求で覆せないことを確認する。送信後はエンジンで出力が確定した直後に応答を失わせ、別の操作による消費を止める。照合後は出力が 1 回分だけ残り、その間に追加された行は次回分になる。

## 範囲と制約

- 初版の消費は単一の出力表への INSERT ... SELECT。MERGE、CTAS、ビュー定義などでの Stream 参照は未対応。Task のスケジューリングと Workflows の本番検証は 2-02 以降で行う。
- 通常版は両端の行をメモリ上で照合する。APPEND_ONLY は中間版も読み、挿入時の値を復元する。大規模な表や長期間未消費の区間での処理時間とメモリ上限は未計測。
- GC 公開処理によって一時的に拒否された場合、契約試験は該当する 409 応答に限って短時間再試行する。履歴の消失や消費競合を成功として扱わない。
