# 計画08【本番】ログインとMCPを Cloudflare で確かめる手順書

段階0の計画08の本番の確認（`docs/plans/stage-0.md` の計画08、[ローカルの記録](../measurements/08-auth-mcp-local.md)）。
エッジ（`apps/edge`、Worker `shirokumalh-edge`）を**本番と同じ設定**で workers.dev にデプロイし、手元から
`test/production.test.ts` を流す。合わせて `wrangler tail` で、要求ごとのCPU時間を集める。

| 受け入れ条件（【本番】） | 確かめ方 |
|---|---|
| ローカルと同じ手順が通る | `production.test.ts`: 最初の管理者（セットアップ用の資格情報）→ Bearer＋PKCE と DPoP の2種類のクライアントで、動的登録・認可・同意・トークン → MCPの `whoami`。拒否（読取だけのスコープでDDL、DPoPのリプレイ、DPoPのトークンをBearerで使う、トークンなし、SQLのスコープなし）。結び付いていない人は登録待ち |
| ログインとトークンの発行がCPU時間の上限に収まる | `verify-auth.sh` が `wrangler tail` の `cpuTime` を経路ごとに集める（上限は `limits.cpu_ms: 10000`） |
| D1の同時実行 | 同時8本の「ログイン → トークン → `whoami`」が失敗しない。tail の例外（`D1_ERROR` など）を数える |

ローカルで確かめた残り（audience違い・期限切れのトークン、同時リフレッシュ）は、本番の設定に依らないので繰り返さない。

## 本番と同じ設定

`deploy-auth.sh` は `wrangler.jsonc` から写し（`wrangler.auth.jsonc`、gitignore）を作ってデプロイする。

| 設定 | 値 | 理由 |
|---|---|---|
| `ALLOW_DEV_SESSIONS` | `0` | 開発用の入口（`/v1/dev/*`、名前だけのセッション）を開けない |
| `FIRST_ADMIN` | `setup` | 最初の管理者は `SETUP_TOKEN` で作る（仕様書 §4.1） |
| `ALLOW_SIGNUP` | 確かめる間だけ `1`、`--close` で `0` | SSOは段階1。段階0の登録はメールとパスワードだけ |
| `ACCOUNT_INSTANCE` | `account-auth-<tag>`（既定 `auth1`） | 最初の管理者を確かに作れるよう、新しい Account DO を使う。計画07の測定のDO（`account-t1-*`）とは別 |
| `PUBLIC_URL` | `https://shirokumalh-edge.<サブドメイン>.workers.dev` | 発行者（`<URL>/api/auth`）とMCPの保護リソース（`<URL>/mcp`） |
| 秘密 | `BETTER_AUTH_SECRET`・`SETUP_TOKEN` | `~/.config/shirokumalh/edge.env`（600）に作って送る。表示しない |

確かめる手順の管理者（`SHIROKUMA_ADMIN_EMAIL`・`SHIROKUMA_ADMIN_PASSWORD`）も同じファイルに作る。メールは `.invalid` のドメインで、届かない。

## Accessの範囲（デプロイの前に決める）

workers.dev は Cloudflare Access の後ろにある。`production.test.ts` は Access のトークン（`cf-access-token`）を付けて送るので、どちらでも流せる。
決めるのは、**外部のMCPクライアント**（Claude などの、Accessのトークンを送れないもの）を通すかどうか。

| 案 | 内容 | 向き・不向き |
|---|---|---|
| A. Accessの後ろのまま（既定） | 手順書のテストだけを流す | 受け入れ条件はこれで確かめられる。外部のMCPクライアントはつながらない |
| B. OAuthとMCPの経路だけ Access を外す | Zero Trust のダッシュボードで、同じホスト名の `/.well-known/*`・`/api/auth/*`・`/mcp`・`/login`・`/consent` に **Bypass** の Access アプリケーションを作る | 外部のMCPクライアントで確かめられる。外した経路はアプリのOAuthが守るが、登録（`/api/auth/sign-up/email`）も外に開くので、`ALLOW_SIGNUP=1` の間は誰でも利用者を作れる（登録待ちで、SQLの権限はない）。確かめた後に Bypass を消す |
| C. Accessのサービストークン | クライアントに `CF-Access-Client-Id`・`CF-Access-Client-Secret` を送らせる | 送れるMCPクライアントが限られる |

Accessの設定の変更は、開発者がダッシュボードで行う。

## 0. 了承が要る操作（実行の前に、開発者に確かめる）

| 操作 | 内容 | 費用の見込み |
|---|---|---|
| デプロイ | `apps/edge/scripts/deploy-auth.sh`。workers.dev を開ける（Accessの後ろ）。登録を開ける | なし |
| 確かめる | `verify-auth.sh` 1回で、Worker の要求が数百、DO・D1 の要求が同程度 | Workers Paid の含まれる量の内。D1 は無料枠の内 |
| 後片付け | `deploy-auth.sh --close`（workers.dev を閉じ、登録を止める）。Worker・DO・D1 は計画09で使うので残す | なし |

**計画07の測定と同じ Worker（`shirokumalh-edge`）をデプロイする**。07の測定の回（デプロイし直して閉じる）と重ならない時間に行う。

## 1. ローカルで確かめる（費用なし）

`wrangler dev` を本番と同じ設定で動かし、同じテストを流す（tail は使わない）。

```bash
apps/edge/scripts/build-core.sh
cd apps/edge && npx wrangler d1 migrations apply shirokumalh-auth-dev --local --env dev
st=$(openssl rand -hex 16)
npx wrangler dev --env dev --port 8799 --var ALLOW_DEV_SESSIONS:0 --var FIRST_ADMIN:setup --var ALLOW_SIGNUP:1 \
  --var ACCOUNT_INSTANCE:account-auth-rehearsal --var SETUP_TOKEN:$st &
# 予行用の edge.env（SETUP_TOKEN=$st、SHIROKUMA_ADMIN_EMAIL、SHIROKUMA_ADMIN_PASSWORD、SHIROKUMA_EDGE_URL=http://localhost:8799）を作る
SHIROKUMA_EDGE_ENV=<予行用の edge.env> NO_TAIL=1 apps/edge/scripts/verify-auth.sh rehearsal
apps/edge/scripts/deploy-auth.sh --dry-run    # 生成する設定を見るだけ
```

予行（2026-12-02）では、最初の回（管理者を作る）と2回目（作成済み）のどちらも通り、同時16本でも失敗しなかった。
この予行で、**同時のMCPの要求が別の要求のDOの入口を使う不具合**を見つけて直した（`apps/edge/src/mcp/server.ts`。Workersでは
`Cannot perform I/O on behalf of a different request` になる）。

## 2. デプロイして確かめる

```bash
wrangler whoami                                   # ログインしていなければ wrangler login
apps/edge/scripts/build-core.sh
apps/edge/scripts/deploy-auth.sh                  # 本番の設定、登録を開ける
cloudflared access login "$(sed -n 's/^SHIROKUMA_EDGE_URL=//p' ~/.config/shirokumalh/edge.env)"
apps/edge/scripts/verify-auth.sh first            # 最初の管理者を作る回
apps/edge/scripts/verify-auth.sh second           # 作成済みの回（CPU時間の標本を増やす）
apps/edge/scripts/deploy-auth.sh --close          # 閉じる
```

- 結果は `target/edge-auth/<時刻>-<label>-{report.json,tail.jsonl,cpu.json}`。
  - `report.json`: 手元で測った時間（登録・ログイン・トークン・`whoami`）と、同時の回の失敗。
  - `cpu.json`: 経路ごとのCPU時間と壁時計の時間（p50・p95・最大）、結果（`ok`・`exceededCpu` など）、例外。
- `cpu.json` の `events_without_cpu_time` が要求の数と同じなら、tail がCPU時間を出していない。そのときは、ダッシュボードの Workers の Observability（呼び出しごとのCPU時間）で見る。
- 案Bを選んだときは、Bypass を作った後に、外部のMCPクライアント（例えば Claude のカスタムコネクタ）で `https://<URL>/mcp` につなぎ、`whoami` を呼ぶ。

## 3. 記録と後片付け

- 結果は `docs/measurements/08-auth-mcp-production.md` に書く。書く内容は次のとおり。
  - 受け入れ条件ごとの合否。
  - ログイン（`POST /api/auth/sign-in/email`）・登録・トークン（`POST /api/auth/oauth2/token`）・認可・同意・`POST /mcp` のCPU時間。
  - D1の例外と、同時の回の結果。
- `deploy-auth.sh --close` で workers.dev を閉じ、登録を止める。案Bの Bypass を消す。
- 請求の画面で、Workers・Durable Objects・D1 の要求数を確かめる。
