# 1B-08 クエリの再利用とメタデータ

2026-12-21（日本時間）。[段階1の計画](../plans/stage-1.md#1bの計画)と[互換仕様](../spec/snowflake-compat.md) §9.10、§9.12 に基づく。

## 判定

**ローカルで受け入れ条件3項目に合格。** Wrangler の Workers とネイティブの Node を別々のアカウント状態で動かし、Rust エンジン、Lakekeeper、SeaweedFS に接続した。Cloudflare 本番での測定と 1B-09 の画面受け入れは含まない。

| 受け入れ条件 | 両環境で確認した結果 |
|---|---|
| 他人の結果を読めない | 管理者が作った結果の UUID を、同じ表の SELECT を持つ別ユーザーに渡した。RESULT_SCAN と GET_QUERY_OPERATOR_STATS はともに OBJECT_NOT_FOUND。 |
| 権限を下げた後に読めない | 同一ユーザーでセカンダリロールを無効にし、ACCOUNTADMIN から表を読める R へ降格。元の ID の再利用を拒否した。別途、一般利用者の SELECT を取り消した場合も拒否した。 |
| GET_DDL の再実行で同じ定義を作れる | NOT NULL、VARCHAR(23)、名前付き主キー、引用符を含む列コメント、表コメントのある表を削除し、出力した SQL をそのまま実行。再取得した DDL は一致した。シーケンス、Secure View、Secure Function、内部ステージ、ファイル形式、マスキングポリシーも同じ手順で確認した。 |

## 保存結果の検証

- [保存処理](../../apps/edge/src/query/store.ts)は取得済みの Arrow IPC を保存する。1ページ1行で 3、7、11 を取得し、元表に 21 を追加した後の再利用でも 3、7、11 が返った。現行表と保存結果を外部結合して差分を取ると 21 だけが返った。ページ指定なし、クエリ ID の明示、直前の ID、外側の絞り込み・演算も試した。210万文字を再取得し、SQL の LENGTH で一致を確認した。
- [再認可](../../apps/edge/src/warehouse/gate.ts)では実行者、ロール、権限の版、オブジェクトの版、セッション文脈、束縛後の定義を再照合し、認可に使うマッピング表のスナップショットも照合する。行アクセスの対応表から 3 だけを消すと、旧ページは HTTP 404、RESULT_SCAN は OBJECT_NOT_FOUND となり、新規 SELECT は 7 だけを返した。
- マスキングを付けると直前の結果は無効になり、新しい結果を読み直すと 0 が返った。マスキングを解除するとその結果も無効になった。
- 時刻依存の行アクセスではページ指定時も最初のストリームだけ読めた。[時刻を制御した試験](../../apps/edge/test/result-scan.test.ts)では保存後 86,399,999 ミリ秒で成功し、86,400,000 ミリ秒で保存物が残っていても拒否した。転送中止、保存物の読み出し中に認可が変わる場合、セッションをまたいだ LAST_QUERY_ID も検査した。
- 初回ストリームの保存は16 MiBまで。ページ指定がある場合も RESULT_SCAN の入力は1文合計16 MiBまで。保存時と同じウェアハウスを選ぶ。メタデータ照会・再利用結果の再保存、書き込み、再利用と採番の同時実行は対象外。通常の SELECT を再実行したときの自動キャッシュは段階2。
- LAST_QUERY_ID() は同じセッションの直前の成功した文を指す。SHOW TABLES 等の一覧は SQL と照合値を保存し、読み取りとして再評価した権限と全行が一致する場合に返す。一覧自体が変わっても旧結果は返さない。GET_QUERY_OPERATOR_STATS は保存したプロファイルのうち閲覧可能な演算子を返し、測定値のない欄は NULL とする。

## メタデータの境界

- [定義と参照](../../crates/sql/src/metadata.rs)は制御プレーンで解決する。所有者以外の Secure View と Secure Function の GET_DDL を拒否し、FUNCTIONS で定義を NULL にする。外部ステージの資格情報や、単一の CREATE で再現できない行アクセス割り当て・表固有の保持期間は DDL に出力せず、未対応として拒否する。シーケンスは開始値と増分を再現する。
- POLICY_REFERENCES はポリシー名と、参照元名・種別の両方向から確認した。指定対象の所有権を要求し、見える相手だけを返す。段階2の ACCOUNT_USAGE.POLICY_REFERENCES は含まない。
- [INFORMATION_SCHEMA](../../crates/sql/src/information.rs) は 1B の7ビューと既存の LOAD_HISTORY に対応。シーケンスの NEXT_VALUE を文字列に変換し、9007199254740993 の全桁が保たれることを確認した。ACCOUNT_USAGE は ACCOUNTADMIN に限定する。DATABASES、SCHEMATA、TABLES、COLUMNS、VIEWS の DELETED は祖先の削除も反映する。削除済みの情報はカタログの保持範囲内で、即時削除されるビューは直近1,024件まで親スキーマが残る間に参照できる。
- [稼働履歴](../../crates/adapters/cloudflare/src/account/metering.rs)は制御プレーンの記録から再構成する。起動・停止・SMALL へのサイズ変更を確認した。実行時間 RUN_TIME_MS は実体ごとの稼働時間で、稼働中の END_TIME は NULL。待機プールの待機分は除外し、イベントと終了済み区間は各直近10,000件を保持する。請求額は推定しない。

## 回帰試験

- Rust は436件合格、7件は通常実行の対象外。依存関係の検査、整形、Clippy と `git diff --check` に合格した。

- TypeScript の型検査と362件の試験に合格。10件は通常実行でスキップ、1件は未実装。ネイティブ版で起動枠の確保直後に終了すると停止中にも稼働時間を計上する事象を確認し、起動中のサイズも終了時に精算するよう修正した。[起動中の終了試験](../../apps/edge/test/processes.test.ts)を追加した。
- 共通試験は両環境で SQL 530手順、OIDC 19手順、管理者操作19手順が一致。Chrome、CLI、MCP、監査、永続化直後やコミット応答の消失後の再起動・再送を含む。この共通試験後に追加した転送量・期限の境界、列の一覧表示、シーケンスの精度は専用試験または単体試験で再確認した。

## 再現手順

ローカルの依存サービスを起動した状態で、リポジトリ直下から実行する。専用試験と共通試験は同じビルド成果物を使うため順番に実行する。

```sh
LH_TEST=metadata bash scripts/gc-contracts.sh
pnpm typecheck && pnpm test
source deploy/native/env.sh
cargo fmt --all -- --check && scripts/check-zero-deps.sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -j 4
SHIROKUMA_BROWSER_TEST=1 CHROME_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" bash scripts/contracts.sh
```

[専用試験](../../apps/edge/test/metadata-contract.mjs)ではローカルの試験用ログインを使う。ブラウザを含む共通試験はローカルの OIDC 発行者を使う。
