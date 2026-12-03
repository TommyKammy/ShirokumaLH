# 08 Better Auth＋MCP on Workers（本番）

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画08【本番】（手順は `docs/ops/production-08-auth.md`、ローカルは [08-auth-mcp-local.md](08-auth-mcp-local.md)） |
| 日時 | 2026-12-03 09:22〜09:23Z（日本時間 18:22〜18:23）。2回（`first`: 最初の管理者を作る回、`second`: 作成済みの回） |
| 版 | main `9522850`（PR #26）。wrangler 4.168 |
| 環境 | Cloudflare本番（Workers Paid）。workers.dev は Access の後ろ（案A）。手元は日本 |
| 対象 | `apps/edge`（Worker `shirokumalh-edge`、Account DO `account-auth-auth1`、D1 `shirokumalh-auth`） |
| 設定 | `ALLOW_DEV_SESSIONS=0`、`FIRST_ADMIN=setup`、`ALLOW_SIGNUP=1`（確かめる間だけ）。終わった後に `deploy-auth.sh --close`（workers.dev を閉じ、`ALLOW_SIGNUP=0`） |
| 条件 | `test/production.test.ts`（`LIVE_REPEAT=3`、`LIVE_CONCURRENCY=8`）。CPU時間は `wrangler tail --format json` の `cpuTime` |

## 結果

**合格**。2回とも `production.test.ts` が通り、tail に例外はなかった。

| 受け入れ条件（【本番】） | 結果 |
|---|---|
| ローカルと同じ手順が通る | 合格。最初の回で、誤ったセットアップ用の資格情報は403、正しいものは201で管理者（`ADMIN`、`ACCOUNTADMIN`）ができた。2回目の作成は拒否。2回目の回は「作成済み」を確かめて先へ進んだ。Bearer＋PKCE と DPoP の2種類のクライアントで、動的登録 → 認可 → 同意 → トークン → MCPの `whoami` まで通った。拒否（読取だけのスコープでのDDLは `INSUFFICIENT_PRIVILEGES`、DPoPのリプレイ・DPoPのトークンをBearerで使う要求・トークンなしは401、SQLのスコープなしは403 `insufficient_scope`）。開発用の入口は閉じている（401・403）。結び付いていない人は登録待ち（202）で、`run_sql` は実行しない |
| ログインとトークンの発行がCPU時間の上限に収まる | 合格。最大は ログイン（`POST /api/auth/sign-in/email`）の285 ms。上限（`limits.cpu_ms: 10000`）の3%以下 |
| D1の同時実行 | 合格。同時8本の「ログイン → トークン → `whoami`」が、2回とも失敗なし（2.8秒・2.7秒）。tail の例外（`D1_ERROR` など）は0件 |

**CPU時間**（tail の `cpuTime`、2回の合計。ms）

| 経路 | 標本 | CPU p50 | CPU 最大 | 壁時計 p50 | 壁時計 最大 |
|---|---|---|---|---|---|
| `POST /api/auth/sign-in/email`（ログイン） | 16 | 158〜165 | 285 | 363〜381 | 536 |
| `POST /api/auth/sign-up/email`（登録） | 2 | 131〜145 | 145 | 240〜323 | 323 |
| `POST /api/auth/oauth2/register`（動的登録） | 3 | 114〜135 | 135 | 308〜382 | 382 |
| `GET /api/auth/oauth2/authorize`（認可） | 4 | 111 | 116 | 346 | 379 |
| `POST /api/auth/oauth2/consent`（同意） | 5 | 26〜31 | 74 | 261〜277 | 353 |
| `POST /api/auth/oauth2/token`（トークン） | 3 | 30〜54 | 54 | 308〜368 | 368 |
| `POST /mcp` | 3 | 2〜81 | 81 | 3〜127 | 127 |
| `POST /v1/setup` | 4 | 7〜8 | 8 | 58〜166 | 166 |
| `POST /v1/sessions` | 5 | 5〜10 | 10 | 67〜80 | 674 |
| Account DO（DOの呼び出し） | 27 | 0 | 10 | 17〜21 | 38 |

**手元で測った時間**（参考。インターネットの往復と Access を含む。ms）

| 操作 | `first` p50 / 最大 | `second` p50 / 最大 |
|---|---|---|
| 登録 | 320 | 444 |
| ログイン | 305 / 381 | 300 / 370 |
| トークン（動的登録 → 認可 → 同意 → トークン） | 1,058 / 1,106 | 1,003 / 1,039 |
| `whoami` | 71 | 62 |

結果のファイルは `target/edge-auth/20261203T092237Z-first-*` と `20261203T092314Z-second-*`。

## 分かったこと

- **CPU時間の大半はパスワードの扱い**。ログイン・登録は 130〜290 ms で、パスワードのハッシュ（Better Auth の既定の scrypt）が大半と見られる。動的登録は114〜135 ms、認可は約110 ms、トークンの発行は30〜54 ms（内訳は測っていない）。どれも上限（10秒）から遠い。Workers の既定の上限（30秒）を下げても、1秒で十分に収まる。
- **壁時計の時間の大半は D1 の往復**。ログインで約360 ms、トークンの流れの各段で250〜380 ms。D1 のプライマリは1か所なので、要求ごとに D1 の場所との往復を払うと見られる（D1 の場所は記録していない）。トークンの流れ全体（4つの要求）で、手元から約1秒。
- **`POST /mcp` の最初の呼び出しは約80 ms のCPU**（Account DO のセッションを開き、core.wasm を使う）。2回目以降は 2 ms。
- **tail は標本で、全部の要求を出さない**。1回の確かめで要求は100を超えるが、tail に出たのは各37件。同時8本の要求が重なると落ちる。CPU時間の値は標本の値で、合否の判断（上限から2桁の余裕）は変わらない。全部の要求を見るには、ダッシュボードの Workers Observability を使う。

## 確かめる途中で分かったこと（手順）

- **workers.dev を閉じた直後に開け直すと、しばらく `cloudflared access token` が空を返す**。Access がまだ Worker を見つけていないため。空のトークンを使い続けた要求は、すべて Access のログインへの302になる。
  - 計画07の朝の回（2026-12-03 09:01 JST）がすべて302で測れなかったのも、この理由だった（トークンの期限切れではない。トークンは24時間有効）。
  - 確かめる手順は、開いている間にトークンを取り、空なら止める。07の測定の後に閉じずに08へ進んだ。
- 予行（2026-12-02）で見つけた、同時のMCPの要求が別の要求のDOの入口を使う不具合は、PR #26 で直してあり、本番の同時8本でも起きなかった。

## 後片付け

- `deploy-auth.sh --close` で workers.dev を閉じ、登録を止めた（2026-12-03 09:23Z。外からは404）。
- Worker・Account DO（`account-auth-auth1`）・D1 は計画09で使うので残す。D1 には確かめる手順の利用者（管理者と、結び付いていない人）とクライアントの登録が残る。
- 請求の画面での要求数の確認は残っている。
