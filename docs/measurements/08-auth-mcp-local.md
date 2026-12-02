# 08 Better Auth＋MCP on Workers（ローカル）

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画08（ローカルで確かめる範囲） |
| 日時 | 2026-12-01 |
| 版 | ブランチ `feat/stage0-08-auth-mcp`。`better-auth` 1.7.29、`@better-auth/mcp` 1.7.29、`@better-auth/oauth-provider` 1.7.29、`@modelcontextprotocol/server` 2.4.0（MCP 2026-07-28）、`@modelcontextprotocol/client` 2.4.0（テスト）、`jose` 6、`apache-arrow` 21.2.0、wrangler 4.168、Node 26 |
| 環境 | ローカル。Apple M3 Ultra、macOS 27.2.1。契約テストはNodeのプロセス内（Better Authの保存先は `node:sqlite`）、疎通は `wrangler dev`（workerd、ローカルのD1） |
| 対象 | `apps/edge/src/auth`、`apps/edge/src/mcp`、`apps/edge/src/statement.ts`、`crates/adapters/cloudflare`（ログインとセットアップの記録、スコープの判定） |
| 条件 | 時間は参考値で、合否に使わない。【本番】の測定は行っていない |

## 結果

**合格**（ローカルの範囲。1件は段階1Bのシーケンスを待つ）。`apps/edge/test/mcp.test.ts` の11件と、`wrangler dev` に対する `test/live.test.ts` が通る。

| 受け入れ条件 | 結果 |
|---|---|
| Bearer＋PKCEだけに対応したクライアントで、OAuth 2.1接続 → ツールの一覧 → 本人確認 | 合格。動的登録（DCR）→ ログイン → 認可（PKCE S256、`resource`）→ 同意 → トークン → MCP（公式SDK v2のクライアント、2026-07-28）で `tools/list` と `whoami` |
| DPoP対応のクライアントで、同じ流れ | 合格。トークンは `token_type: DPoP`。要求ごとに新しい証明（`ath` 付き）を付けて `whoami` まで通る |
| audience違いのトークンではツールを実行しない | 合格。同じ認証DB・同じ鍵で別の保護リソースに向けて発行したトークンは401 |
| 期限切れのトークン | 合格。401 |
| スコープ不足のトークン | 合格。SQLのスコープがないトークンはMCPの入口で403（`insufficient_scope`）。文ごとには、必要な能力がスコープにない文を `INSUFFICIENT_PRIVILEGES` で拒否する |
| 読取だけのスコープで、`NEXTVAL` やDDLを含む文を拒否する | 合格。`CREATE TABLE`・`INSERT`・`SELECT seq.NEXTVAL`・`GRANT` を拒否し、エンジンに届かない。`SELECT` と `SHOW` は通る |
| 定義の中で `NEXTVAL` を使うビュー越しの読み取りも拒否する（11との統合後） | **保留**。`CREATE SEQUENCE` は段階1Bで、ビューの定義は存在しないシーケンスを `invalid identifier` で拒否するため、このビューをまだ作れない。ビューを展開して能力を合成する判定は `crates/sql/tests/classify.rs` で確かめてある。MCPを通したテストは `it.todo` に置き、シーケンスが入ったら有効にする |
| 同時リフレッシュでトークンのローテーションが壊れない | 合格（下の「分かったこと」）。同時の2本のうち1本が `invalid_grant` になっても、トークンの系列は失効せず、30秒の再送の猶予の間にやり直せば勝った側と同じ応答が返る。新しいリフレッシュトークンで続けられる |
| DPoPのリプレイを拒否する | 合格。同じ証明の2回目は401。DPoPに結び付いたトークンをBearerとして使う要求、別の鍵の証明も401 |

## 決めたこと

- **MCPのSDK**: FastMCP 4.30.2 の `EdgeFastMCP` は、READMEでも組み込みの認証が将来の対応で、Honoのミドルウェアで入口を守るだけ（本人の情報がツールに届かない）。`@better-auth/mcp` 1.7.29 は公式MCP TypeScript SDK v2の `createMcpHandler`（`legacy: "reject"`）を `requireMcpAuth` の後ろに置く前提で、検証済みのトークンの内容を `authInfo` としてツールに渡せる。**公式SDK v2に切り替えた**（ADR-0001 §5を更新）。MCPは2026-07-28だけを受ける（2025年版のクライアントは、バージョンの不一致のエラーになる）。
- **補助関数と保存先**: 入口は `requireMcpAuth`（署名・発行者・audience・期限・DPoPの証明を確かめる）。DPoPの使用済みの記録は、既定どおり認証DB（CloudflareではD1、Nodeでは `node:sqlite`）に置く。`createMcpProtectedRequestHandler` の既定のメモリの保存先は使わない。D1は1つのプライマリへの書き込みで強整合。
- **設定**: `jwt({ disableSettingJwtHeader: true, jwt: { issuer } })`、`mcp({ resource: "<公開URL>/mcp", loginPage: "/login", consentPage: "/consent", scopes: [openid, profile, email, offline_access, sql:read, sql:write, sql:admin, sql:egress], allowDynamicClientRegistration, allowUnauthenticatedClientRegistration, clientRegistrationDefaultApplicationType: "infer" })`、`disabledPaths: ["/token"]`。リフレッシュの再送の猶予は `mcp()` の既定（30秒）、アクセストークンは1時間、PKCEはS256が必須。メールとパスワードのログインは段階0の開発用で、本番は `ALLOW_SIGNUP=0`（SSOは段階1）。
- **スコープと能力**: `sql:read`・`sql:write`・`sql:admin`・`sql:egress` が文の能力（読取・書込・管理・外部送信。仕様書 §9）に対応する。MCPの入口は `sql:read` を必須にし、文ごとの判定はDOの中のcore.wasmで行う（制御プレーンの文はAccount DO、ウェアハウスの文はウェアハウスのDOの束縛で。エッジでは判定しない）。
- **利用者との対応（仕様書 §4.1）**: Better Authの利用者IDを `sub`、認証の発行者（`<公開URL>/api/auth`）を `iss` とする外部IDで、SQLの利用者に結び付ける。結び付いていない人のログインはコアの `resolve_login` で登録待ちになり、SQLの権限を何も持たない（MCPの `whoami` は登録待ちを返し、`run_sql` は実行しない）。
- **最初の管理者（仕様書 §4.1）**: 本番の既定は、セットアップ用の資格情報（`wrangler secret put SETUP_TOKEN`）。ログインした人が `POST /v1/setup` で示すと、その人の外部IDで最初のACCOUNTADMINを作る（比較は長さによらず一定の時間。2回目はできない）。管理者がいない間は、ログインしてもセッションを開けない（先着を管理者にしない）。開発用（`FIRST_ADMIN=dev`）は従来どおり `ADMIN` を置く。
- **MCPのセッション**: 利用者（`sub`）とMCPのクライアント（`client_id`）の組ごとに、Account DOのセッションを1つ開いて使い続ける（`USE WAREHOUSE` などは次の呼び出しにも残る）。鍵は組のSHA-256。
- **結果の形**: `run_sql` は、エンジンのArrow IPCをJSONの行にして返す（1,000行で切り、`truncated` を付ける）。
- **D1のマイグレーション**: `apps/edge/migrations/0001_better_auth.sql`。Better Authの今の設定から作った表と同じであることを `test/auth-schema.test.ts` が確かめる（設定や版を変えて表が変わればテストが落ちる）。

## 分かったこと

- **同時のリフレッシュ**: `@better-auth/oauth-provider` は、古いリフレッシュトークンを「失効していなければ失効させる」条件付きの更新で回し、勝った要求の応答を暗号化して保存する。再送の猶予（30秒）は、この保存の後に届いた同じ要求に同じ応答を返す仕組みなので、本当に同時に届いた2本のうち1本は `invalid_grant` になりうる。このとき系列は失効しない。勝った側の新しいリフレッシュトークンは使い続けられ、負けた側もやり直せば同じ応答を受け取る。MCPのクライアントがリフレッシュを1本ずつにすれば問題にならない。D1でも同じ条件付きの更新になる。
- **MCPのクライアントの既定**: 公式SDK v2のクライアントは、既定では2025年版の手順でつなぐ。2026-07-28のサーバーにつなぐには `versionNegotiation: { mode: { pin: "2026-07-28" } }`（か `"auto"`）が要る。
- **Workersの束の大きさ**: core.wasm・Better Auth・MCP SDK・Arrowを含めて、8.5 MB（gzipで1.7 MB）。Workers Paidの上限（圧縮後10 MB）に収まる。無料プランの上限（3 MB）にも収まる。
- **時間（参考値、`wrangler dev`、ローカルのD1）**: 登録 60 ms、ログイン 39 ms、動的登録＋認可＋同意＋トークン 29 ms、`whoami` 6 ms。パスワードのハッシュ（scrypt）がログインの大半を占める見込みで、本番ではCPU時間（上限は `cpu_ms: 10000`）を測る。

## 本番（08）に向けて

- D1を作って（`wrangler d1 create shirokumalh-auth`）マイグレーションを当て、`BETTER_AUTH_SECRET` と `SETUP_TOKEN` を秘密に入れ、`PUBLIC_URL` をデプロイ先に合わせる。Cloudflare Accessの後ろでも、MCPのクライアントがOAuthの経路（`/.well-known/*`、`/api/auth/*`、`/mcp`）に届くように、Accessの適用の範囲を決める（Accessの後ろのままでは外部のMCPクライアントは届かない）。
- `test/live.test.ts` と同じ流れを本番のURLに流し、2種類のクライアントで接続と拒否が通ることと、ログインとトークンの発行のCPU時間を記録する。D1で競合（ロック・再試行）が出たら、Better Authの保存先をDurable ObjectsのSQLiteに移して再測定する（段階0の出口の代替案）。

- 手順は [production-08-auth.md](../ops/production-08-auth.md)。本番の設定での予行（2026-12-02、`wrangler dev`）で、同時のMCPの要求が別の要求のDOの入口を使う不具合を見つけて直した（`apps/edge/src/mcp/server.ts`）。Nodeのプロセスの中のテストでは出ない（Workersだけの制約）。

## 再現の手順

```bash
apps/edge/scripts/build-core.sh
pnpm --filter @shirokumalh/edge test
cd apps/edge
printf 'BETTER_AUTH_SECRET=%s\n' "$(openssl rand -hex 32)" > .dev.vars
npx wrangler d1 migrations apply shirokumalh-auth-dev --local --env dev
npx wrangler dev --env dev --port 8799
SHIROKUMA_EDGE_URL=http://localhost:8799 npx vitest run test/live.test.ts --disableConsoleIntercept
```
