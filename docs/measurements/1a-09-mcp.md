# 1A-09 MCPツールの拡充

## 使い方

[段階0の認証と接続](08-auth-mcp-local.md)に従って `/mcp` に接続する。入口では `sql:read` が必要になる。SQL 実行時は現在のロールの権限と、文が必要とする能力に対応するスコープを両方確認する。書き込みには `sql:write`、管理には `sql:admin`、外部送信には `sql:egress` を使う。例えば読み取り元を持つ書き込みでは、読み取りと書き込みが両方必要になる。

`tools/list` で次の6つを取得できる。引数例は `tools/call` の `arguments` に指定する。ロールやウェアハウスは同じ利用者・クライアントのセッションに引き継がれる。

| ツール | 引数の例 | 動作 |
|---|---|---|
| `whoami` | `{}` | 利用者、ロール、ウェアハウス、トークンのスコープを確認する |
| `run_sql` | `{"sql":"USE WAREHOUSE WH"}` | SQL を1文実行する。再送対象の書き込みでは初回から同じ UUIDv7 を `operation_id` に指定する |
| `list_objects` | `{"kind":"table","database":"SALES","schema":"RAW"}` | `SHOW TABLES IN SCHEMA "SALES"."RAW"` で見える表を一覧にする |
| `describe_object` | `{"kind":"table","name":["SALES","RAW","ORDERS"]}` | `DESCRIBE TABLE` で列や制約を確認する |
| `explain` | `{"sql":"SELECT ID FROM SALES.RAW.ORDERS","format":"json"}` | 問い合わせのプランを取得する。`format` は `text` が既定。`json` はプランの JSON 文字列を1行で返す |
| `query_history` | `{"limit":20}` | `INFORMATION_SCHEMA.QUERY_HISTORY` から直近7日間の閲覧可能な履歴を取得する。既定100件、指定範囲1〜1,000件 |

`kind` は `database`、`schema`、`table`、`view`、`warehouse`、`user`、`masking_policy`、`row_access_policy`。一覧では `role` にも対応する。`database` でスキーマやその配下の一覧を、`schema` で表・ビュー・ポリシーの一覧を絞り込める。省略時は SQL の名前解決に従う。名前はカタログ上の大文字・小文字のまま、引用符を付けずに各要素を個別に渡す。通常の識別子は大文字になる。名前中のピリオドは区切りとみなさない。

## 権限と結果

- 4つの新ツールは [SQL の組み立て](../../apps/edge/src/mcp/tools.ts) の後、`run_sql` と同じ経路で実行する。`explain` と `query_history` にはウェアハウスが必要になる。Secure View やポリシーの内部、他の利用者の履歴には [1A-06 の公開範囲](1a-06-audit.md) が適用される。
- SQL 結果はテキスト形式の JSON。列定義は `columns`、各行の値は同じ順の配列 `rows` で返す。制御プレーンの JSON とウェアハウスの Arrow の両方で先頭1,000行・64列までを返す。どちらかを省略した場合は `truncated: true` が付く。必要な列を明示し、絞り込みや並べ替えを指定して再照会する。この上限は返却範囲に適用し、元の SQL の処理件数は変えない。
- SQL の実行は監査ログに経路 `MCP` で記録する。応答に含まれる `query_id` を履歴の `QUERY_ID` と照合できる。履歴照会自体も記録される。`whoami` はログインの確認で、入力スキーマに合わない要求は SQL を実行する前に拒否する。

## 受け入れ試験（2026-12-14）

[公式 SDK を使う試験](../../apps/edge/test/insert-contract/tools-mcp.mjs)を既存の OAuth と SQL の結合試験に追加した。認証にはテスト用の Better Auth 利用者を使う。ローカルの Wrangler とネイティブの両方で以下の手順が成功した。共通の契約試験も SQL 441手順、OIDC 19手順、管理者操作19手順で結果が一致した。

- クライアント登録、PKCE と同意、ツール一覧、本人確認を経てロールとウェアハウスを選択する。所有ロールで表を作成し、データを追加し、別のロールに SELECT を付与する。権限の付与と取り消しも MCP の `run_sql` から実行する。
- 読み取り側のロールで一覧と定義、テキストと JSON のプラン、実データを照合する。Secure View のプランには保護境界が表示され、内部の表やポリシーの名前は表示されない。SELECT を取り消すと一覧から表が消え、定義、プラン、実データの取得はいずれも拒否される。
- 1,001行と65列をそれぞれ取得すると、1,000行と64列で `truncated` が真になる。JSON の制御結果は [境界値の試験](../../apps/edge/test/result.test.ts) でも確認する。
- 各ツールの応答と履歴をクエリ ID で照合し、経路と成功状態を確認する。ウェアハウスの MONITOR 付与中だけ他の利用者の SELECT が見え、リテラルは伏せられていた。同じ利用者がウェアハウスを選択中に実行した SHOW ROLES は見えなかった。取り消し後は SELECT も履歴から消えた。
- [入力・権限の試験](../../apps/edge/test/mcp.test.ts)で引用符などを含む識別子、複数文の拒否、読取スコープでの `NEXTVAL` を含むプランの拒否、未登録利用者の拒否を確認する。

再現には段階0のネイティブ依存とビルド環境を使う。ワークベンチと CLI も併せて確認する場合は [1A-08 の手順](1a-08-cli.md) に従い、契約試験に `SHIROKUMA_BROWSER_TEST=1` を付ける。

```sh
pnpm install --frozen-lockfile
apps/edge/scripts/build-core.sh
pnpm typecheck
pnpm test
deploy/native/up.sh
bash scripts/contracts.sh
```

本番デプロイと外部 IdP を使う通し試験は含まない。シーケンスを使うビューの MCP 試験は、シーケンス自体を実装する 1B-07 まで保留する。
