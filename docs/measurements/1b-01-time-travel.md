# 1B-01 Time Travel

2026-12-21（日本時間）。[段階1の計画](../plans/stage-1.md#1b-01の進め方)の4ステップを完了し、[1B-01の受け入れ条件4項目に合格](#1b-01の完了判定)した。検証環境はローカルの Wrangler 版とネイティブ版。

## 保持期間の変更

[仕様書 §5.2](../spec/snowflake-compat.md#52-パラメータの優先順位) の優先順位を使う。次の例では、対象表の保持期間はスキーマの7日、テーブルの0日、解除後の7日の順になる。0は明示的な設定値として扱う。

```sql
ALTER SCHEMA sales.raw SET DATA_RETENTION_TIME_IN_DAYS = 7;
ALTER TABLE sales.raw.orders SET DATA_RETENTION_TIME_IN_DAYS = 0;
SHOW PARAMETERS LIKE 'DATA_RETENTION_TIME_IN_DAYS' IN TABLE sales.raw.orders;
ALTER TABLE sales.raw.orders UNSET DATA_RETENTION_TIME_IN_DAYS;
SHOW PARAMETERS LIKE 'DATA_RETENTION_TIME_IN_DAYS' IN TABLE sales.raw.orders;
```

| 検査 | 結果 |
|---|---|
| [構文](../../crates/sql/tests/parse.rs) と [制御プレーン](../../crates/sql/tests/control.rs) | 0日・90日を許可。−1日・91日は変更せず拒否。テーブル、スキーマ、データベース、アカウント、既定の1日の順に値と設定元を照合した。 |
| [契約試験](../../tests/contracts/edge.test.ts) | ローカルの Wrangler とネイティブで SQL 455、OIDC 19、管理操作19の計493手順が一致。追加した14手順では設定と解除が制御プレーンを通り、閲覧権限だけのロールは403、非表示の表と存在しない表はともに404となった。 |
| [操作の再送](../../crates/adapters/cloudflare/tests/replica.rs) | 設定後と解除後に記録から状態を再構築。以前の設定を同じ操作 ID で再送しても記録は増えず、解除後の継承値7日を維持した。 |

## コミットの記録

[制御プレーン](../../crates/adapters/cloudflare/src/account/snapshots.rs)は、最初に書き込みを受け付けたときのクエリ ID を操作 ID と一緒に永続化する。操作 ID を省略した DML もサーバーで操作 ID を発行して同じ経路を通す。再送の監査には別のクエリ ID が付く。コミットを特定するのは最初のクエリ ID だけである。

送信前に親スナップショットとスキーマを受付時の版と照合する。カタログでコミットを確認した時点で、保存済みのコミット内容から物理テーブル名、名前空間、テーブル UUID、親と新しいスナップショット ID、スキーマ ID、Iceberg の記録時刻を引けるようにする。初回の親は空を示す。再照合時に表が進んでいても、元のコミット内容を使う。CTAS は作成した表の公開も条件とする。

| 検査 | 結果 |
|---|---|
| [SQL 応答と監査](../../apps/edge/test/insert-contract/probe.mjs) | 操作 ID を省略した初回 INSERT で、応答のクエリ ID と `ACCOUNT_USAGE.QUERY_HISTORY` の値が一致した。 |
| [Iceberg との照合](../../scripts/contracts-row-ids.py) | Wrangler とネイティブで、INSERT VALUES、INSERT SELECT、UPDATE、DELETE、TRUNCATE の5回のコミットを操作 ID で特定した。各回の表 UUID、前後のスナップショット ID、スキーマ ID、時刻が制御プレーンの記録と一致した。 |
| [再起動と再照合](../../crates/adapters/cloudflare/tests/statement_snapshots.rs) | 両環境の永続ログから対応を再構築した。取り込みと公開済み CTAS の初回の親は空。再送、変更0件、無効と確定した操作、権限変更や同名作成競合で公開できなかった CTAS には対応がない。応答を失った UPDATE と公開前の CTAS は停止時点では引けず、再照合でコミットと公開が確定した後に元の ID で引けた。 |
| [精度と旧形式](../../crates/adapters/cloudflare/tests/replica.rs) | `9007199254740993` から `9007199254740995` への変更を正確に復元した。親の不一致は送信前に拒否し、異なる版の証拠も拒否した。クエリ ID を持たない旧形式のログは再生でき、対応を推測して補わない。 |

ステップ2の回帰試験は `cargo test --workspace` で416件、`pnpm test` で336件が成功した（通常実行の対象外を除く）。両環境の契約試験は SQL 455、OIDC 19、管理操作19の計493手順が一致した。

再現にはローカル依存サービスを起動し、`bash scripts/contracts.sh` を実行する。検査は停止中の正本ログを Rust の試験に直接渡す。利用者向けの履歴参照 API は追加していない。

## 過去のデータ照会

独立レビュー R-05 への対応で、[カタログ](../../crates/core/src/catalog/columns.rs)は列変更を公開したときに、公開時刻と Iceberg スキーマ ID の組を記録する。未公開の変更は含めない。保持境界で有効な定義と以後の変更をエンジンへ渡す。同一ミリ秒では最後に公開した定義が有効になる。複製先では選択した列定義が初期値になる。DML の `BEFORE(STATEMENT)` は対象の DML の列定義と親のデータを組み合わせる。直前に列だけが変わってもその変更を保てる。[回帰試験](../../apps/edge/test/clone-contract.mjs)は空表、データあり、複製先、現行ポリシーに必要な列がない場合を含む。

[仕様書 §7.1](../spec/snowflake-compat.md#71-time-travel) の `AT` と `BEFORE` を、実テーブルを読む SELECT で使える。次は受注表に対する例。文 ID には対象表への書き込みが返した `x-shirokuma-query-id`、またはクエリ履歴の該当 ID を指定する。

```sql
SELECT * FROM sales.raw.orders AT(TIMESTAMP => '2026-12-21T01:00:00Z');
SELECT * FROM sales.raw.orders AT(OFFSET => -60 * 5);
SELECT * FROM sales.raw.orders AT(STATEMENT => '<query_id>');
SELECT * FROM sales.raw.orders BEFORE(STATEMENT => '<query_id>');
```

- [SQL の解析](../../crates/sql/src/time_travel.rs)では、時刻文字列、TIMESTAMP 型リテラル、時刻へのキャスト、文字列を1つ取る `TO_TIMESTAMP` 系の変換に対応する。オフセットは0以下の整数秒で、整数の定数演算も使える。列やサブクエリを引数にはできない。
- [制御プレーン](../../crates/adapters/cloudflare/src/account/snapshots.rs)は現在の表に対する SELECT 権限を確認した後に、実効保持期間と対象を決める。文 ID は物理テーブルの一致も確認する。未記録、別表、同名で再作成する前の表の ID には `TIME_TRAVEL_DATA_NOT_AVAILABLE` を返す。
- [エンジン](../../crates/engine/src/time_travel.rs)は、文の開始時刻を基準に相対秒を計算する。明示的な時差がない時刻にはセッションの時間帯を使う。`AT` は指定時点を含み、`BEFORE` は含まない。文 ID では対象のコミットとその親を直接区別し、初回 INSERT の直前には空の表を返す。保持0日、期間外、表作成前、未来、失われた版には同じ利用不可エラーを返す（HTTP 400、SQLSTATE `22000`）。

| 検査 | 結果 |
|---|---|
| [両環境の SQL](../../tests/contracts/edge.test.ts) | 2回の INSERT の間を時刻と相対秒で指定して1行、2回目の直後は2行、初回直前は0行。履歴と現在の結合、別表の ID、同名置換、保持0日、権限がない場合の拒否も確認した。追加23手順を含む SQL 478、OIDC 19、管理操作19の計516手順が一致した。 |
| [Iceberg の境界](../../crates/engine/tests/catalog.rs) | UTC と日本時間で同じスナップショットを選択した。コミット時刻ちょうどの直前・直後、保持期限ちょうどと1ミリ秒超過、親の不一致を確認した。 |
| [制御プレーンの束縛](../../crates/adapters/cloudflare/tests/replica.rs) | 同じ表の異なる版を別名で結合できる。スキーマからの保持期間の継承、権限取り消し後の拒否、無効な引数と演算のオーバーフローも確認した。 |
| [再起動後の照会](../../apps/edge/test/insert-contract/probe.mjs) | 両環境で INSERT、UPDATE、DELETE、TRUNCATE の記録を使って再起動後に読み直した。初回直前と TRUNCATE 後は空、TRUNCATE 直前は1行。再送や変更0件のクエリ ID では読めなかった。 |
| 保存結果の再認可 | 2行の履歴を1行ずつ読み、2ページ目の取得後に保持期間を0日に変更した。同じページの再取得は両環境で404となった。 |
| 旧スキーマの列 | CTAS 後に列を追加し、その列を使う行アクセスポリシーを設定した。現在の表は読めたが、列追加前の版は `POLICY_VIOLATION` で拒否された。 |

ステップ3ではローカル依存サービスを使い、`cargo test --workspace` で418件、`pnpm test` で336件が成功した（通常実行の対象外を除く）。契約試験は `SHIROKUMA_BROWSER_TEST=1 bash scripts/contracts.sh` でブラウザ、CLI、MCP、停止・再起動後の検査を含めて実行した。本番環境は変更していない。

## 過去のデータに適用する現在の権限とポリシー

[権限とポリシーの束縛](../../crates/sql/src/bind.rs)には現在の定義を使う。[ウェアハウス](../../apps/edge/src/warehouse/gate.ts)はキューを出て実行に移る直前の時刻で履歴を解決する。[キューの試験](../../apps/edge/test/authz.test.ts)では、待機中に保持期間を2日に変更し、エンジンに渡した時刻が枠を解放した時刻以降で、保持期間も変更後の値であることを確認した。

[エンジン](../../crates/engine/src/time_travel.rs)は、履歴照会で参照する表を物理名ごとにまとめ、ビューやポリシーの依存先を含めてメタデータを取得する。複数表の取得後、メタデータの場所、表 UUID、現在のスナップショット ID とスキーマ ID を再照合する。途中に更新を検知した場合は全表を取り直す。初回を含めて3回とも安定しなければ `CATALOG_VERSION_CHANGED` を返す。模擬した版の列を使った単体試験で、初回の全体破棄と継続更新時の拒否を確認した。

[両環境の契約試験](../../tests/contracts/edge.test.ts)では、3行の書き込みと更新の後に利用者の権限とポリシーを変更した。書き込みの `AT` と更新の `BEFORE` は同じ過去の3行を指す。

| 条件 | 確認した結果 |
|---|---|
| 現在の SELECT 権限 | 付与前と取り消し後は `OBJECT_NOT_FOUND`。書き込み後に付与すると照会できた。 |
| 行制限とマスク | 管理者には過去の3行の元の値、一般利用者には許可された地域だけが見えた。利用者の値は `***` となり、元の値を WHERE で指定しても0行。マスク解除後は許可された行の元の値が見えた。 |
| マッピング表の時点 | 利用者が直接読めない表をポリシー所有者の権限で参照した。対応を west → east → west と変えると、同じ履歴の結果が ID 3 → 1・2 → 3 と変わった。直接の読み取りも一時的に許可し、同じ SQL でマッピング表の過去版を結合すると、結合列は west、行制限は現在の east だった。 |
| 入れ子の行制限 | マッピング表自体にも行制限を付けると、元の実行者に応じて一般利用者は0行、管理者は東の2行だった。 |
| 保存結果 | ポリシー設定前の保存ページは設定後に404。マスク済みの結果は1行ずつ取得でき、マッピング表の更新後に同じページを再取得すると404となった。 |
| 列の同一性 | 現行スキーマと過去のスキーマを Iceberg の field ID で対応付けた。改名した列には現在のマスクが効いた。元の名前で追加した別の列をマスク対象にした場合は、ID しか選択しない文も `POLICY_VIOLATION`（HTTP 422）になった。追加した列がマスクの第2引数だけの場合も同様に拒否した。 |

## 1B-01の完了判定

**合格（ローカルの Wrangler 版とネイティブ版）。** [計画の受け入れ条件](../plans/stage-1.md#1bの計画)の4項目を満たした。

| 受け入れ条件 | 判定と根拠 |
|---|---|
| 3種類の指定で正しい版を読む | 合格。時刻、相対秒、クエリ ID によるスナップショット選択とコミット直前・直後の境界を照合した。再起動後も元のクエリ ID で読めた。 |
| 保持期間外を拒否する | 合格。保持期限を1ミリ秒超過した指定と保持0日の照会は `TIME_TRAVEL_DATA_NOT_AVAILABLE` になった。 |
| 過去の照会にも現在の保護を適用する | 合格。権限の付与と取り消し、実行者別の行制限、マスク、マッピング表の更新、保存ページの再認可を確認した。 |
| 必要な列が過去にない場合は拒否する | 合格。行制限の入力、マスク対象、マスクの追加引数のいずれが欠けても `POLICY_VIOLATION` となった。 |

最終の回帰試験では `SHIROKUMA_BROWSER_TEST=1 bash scripts/contracts.sh` で、SQL 530手順（今回追加した52手順を含む）、OIDC 19手順、管理操作19手順の計568手順が両環境で一致した。ブラウザ、CLI、MCP、停止・再起動後の検査も通過した。ローカル依存サービスを使った `cargo test --workspace` は420件、`pnpm test` は337件が成功した（通常実行の対象外を除く）。Rust のフォーマット、依存関係、Clippy、TypeScript の型検査も通過した。

今回の判定は実テーブルの読み取り専用 SELECT を対象とする。スナップショットの期限切れとファイル回収は1B-02、ワークベンチの専用画面は1B-09、本番確認は1B-10で扱う。今回、本番環境の変更は行っていない。
