# 観測用認証プローブと使用量予行（B0-02）

`apps/edge/scripts/observation-probe.mjs` は、3E-01B の朝夜 p95 観測で使う正規認証の測定クライアントと、実行前のオフライン使用量予行の手順書。本番環境への実行、課金、デプロイはこの手順では行わない（実行は別途の合意後）。

## 1. 接続と認証

- 接続先は環境変数 `SHIROKUMA_EDGE_URL` の**固定 HTTPS オリジン**だけ。パス・クエリ・フラグメント・ユーザー情報を含む値は拒否する。HTTP やリダイレクトは追わない（`redirect: "manual"`、3xx は拒否）。全リクエストをこのオリジン上の固定パスに限定する。
- 認証は正規ログイン後に `POST /v1/sessions` を `X-Shirokuma-Observation: 1` 付きで開いて発行された **`lho.<発行unixミリ秒>.<newToken()>`** 形式の短期 SQL セッショントークンを、環境変数だけから読む。`SHIROKUMA_SQL_SESSION_TOKEN`（互換別名 `SHIROKUMA_SQL_TOKEN`）を設定する。両方が異なる値のときは失敗する。
  - クライアントは形式全体（`lho.` 接頭辞、正の unix ミリ秒、43 文字の base64url トークン）を検査する。旧形式の不透明トークン、`lhp.`（PAT）、`lhc.`（CLI）は拒否する。
  - このトークンの **30 分制限は観測 API だけの制約**。同じトークンで通常 SQL セッションの権限が自動的に消滅するわけではない。測定後は、当該セッションも明示的に失効させる。トークンは引数・ファイル・ログ・JSON に書かない。
- Cloudflare Access の後ろでは、旧版互換のため `SHIROKUMA_ACCESS_TOKEN` を `cf-access-token` ヘッダーで送る。または `CF_ACCESS_CLIENT_ID` と `CF_ACCESS_CLIENT_SECRET` の両方を設定すると `CF-Access-Client-Id` / `CF-Access-Client-Secret` ヘッダーで送る。片方だけの設定は拒否する。
- 送信先は次の2つだけ。
  - `POST /v1/observation/authz-probe` — 本文は常に `{"path":2,"sql":"SELECT 1","warehouse_id":...,"check":true|false}`。並行負荷も同じ固定 probe（`check:true`）だけを使い、`/v1/sql` などには送らない。
  - `POST /v1/observation/placement` — 本文は `{"warehouse_id":...}` のみ。
- `warehouse_id` は 32 桁の小文字16進。`--warehouse-id` または環境変数 `SHIROKUMA_OBSERVATION_WAREHOUSE_ID` で渡す（秘密ではないが対象の取り違えを避ける）。
- ヘッダーは旧 `authz-probe.mjs` 互換の `content-type: application/json`・`authorization: Bearer ...`・Access 用ヘッダー。応答ヘッダー `x-shirokuma-server-ms` をサーバー内時間として記録する。

## 2. 無指定時のオフライン使用量予行

引数なし（または `--estimate`）は**ネットワークに一切接続せず**、環境変数の秘密も読まず・表示せず、0/8 並行の見積もり JSON を出力する。

```bash
node apps/edge/scripts/observation-probe.mjs
```

- 既定は正式条件: `warmup 100`、`pairs 1000`、並行 `0` と `8`、path 2、`SELECT 1`。朝夜2回（morning / night）の両方を前提にする。
- 1条件の HTTP リクエストは、コールド probe 2 + placement 2 + 測定 `2*(warmup+pairs)` + 並行負荷。並行8本の負荷要求は `8 * 2*(warmup+pairs)` と見積もる。既定の総リクエスト上限は、並行がある場合だけ安全側に `load * (4*(warmup+pairs) + 256)` の余裕を足す。
- **DO 係数**は新経路（sessionIdentity / ownsSession / workbenchSession / 監査 / 配置 / Gate 等）を安全側に見た仮値で、既定は `check_true=10`、`check_false=10`、`placement=10`。**B1 で実測して見直す。** `--do-check-true`・`--do-check-false`・`--do-placement` で指定でき、**有限かつ 1 以上**の数のみ許可する（1 未満・0 相当・端数丸めで 0 になる値・非数・無限大は拒否）。
- **再試行は一切しない。** 全送信試行を総リクエスト上限に数え、最大 DO 見積もりは `上限 × 最大 DO 係数` とする（再試行の上積みや別枠の二重算入はしない）。各条件の `max_do_requests` と `max_do_requests_detail` に入る。
- **4 万件は HTTP ではなく DO の暫定枠（40,000）**。見積もりは 0 並行・8 並行の各条件、その合計、朝夜2回分の合計（`totals`）を出す。
- `production_feasible` と `production_blockers` は次をすべて反映し、**どれか1つでも欠ける・満たさない場合は本番不可**:
  - `formal`（`pairs >= 1000` かつ `warmup >= 100`）
  - 朝夜両方の 0/8 全条件がそろっていること（`missing_condition:load_0` / `load_8`）
  - DO 暫定枠 40,000（朝夜2回 × 0/8 の最大 DO 合計 `totals.morning_night_max_do_requests`。超過は `do_quota_exceeded`）
  - 明示予算 `--do-budget` があること（`missing_do_budget`）と各条件の最大 DO 見積もりが予算内であること（`do_request_budget_exceeded:load_N`）
  - 各条件の `fits_request_cap`（`request_cap_insufficient:load_N`）
- 既定の正式条件では 0 並行 2,204＋8 並行 19,804＝1回 22,008（朝夜2回 44,016）HTTP リクエスト。既定の上限まで使う最大 DO 見積もりは 0 並行 22,040＋8 並行 394,520＝1回 416,560、朝夜2回で **833,120** となり、`production_feasible: false`、`production_blockers` に `missing_do_budget` と `do_quota_exceeded` が入り、注記に**本番不可**と出る。
- **B1 の 50/100 対は短縮予行であり正式扱いにしない。** `--pairs 50` / `100` の見積もり・実行結果は `formal: false`、`qualification: "non_formal"`、`formal_requirements.b1_short: true` になる。正式条件は `pairs >= 1000` かつ `warmup >= 100`。
- **B1 縮小案の例（各係数 10、正式扱い不可）**:
  - 50 対・warmup 5・上限 120・並行 0: 基礎 114 リクエストで `fits_request_cap: true`、最大 DO 1,200（予算 1,200）。`planEstimate` は B2 の4条件見積もりなので `production_feasible: false`（`non_formal` と `missing_condition:load_8`）だが、**単条件の `--execute` は通る**。
  - 100 対・warmup 5・上限 2,400・並行 8: 基礎 214＋負荷 1,680＝1,894 リクエストで `fits_request_cap: true`、最大 DO 24,000（予算 24,000）。`planEstimate` の B2 見積もりでは朝夜2回合計 48,000 で `do_quota_exceeded` になるが、**単条件の `--execute` は通る**。
  - B1 は B2 の4条件本測定ではないため、`--execute` は「明示した当該条件の `--do-budget`」と「DO 暫定枠 40,000」の**小さい方**でその1条件を判定する。複数回の B1（別条件・再試行）は 40,000 枠を共有するので、実行のたびに最大 DO 見積もりと実績を台帳へ記録し、残枠（持ち越し）を管理する。台帳の持ち越し込みで 40,000 を超える見込みなら次を実行しない。
- **B2（朝夜両方 0/8 の4条件本測定）** は `--estimate` の4条件見積もりと `production_feasible` / `production_blockers` の判定を維持する。B1 の単条件実行が通っても B2 の本番可を意味しない。
- 見積もりは係数に線形で、実際の課金・要求数を保証しない。本番の使用量と照合する。

## 3. 明示実行（期間・総リクエスト上限・中断・DO 予算）

実行は `--execute` を明示したときだけ。指定しない限りオフライン見積もりのまま。

- `--execute` では `--do-budget` が**必須**。`--do-budget` 自体が 40,000 を超える場合は通信前に拒否する。当該条件の最大 DO 見積もり（`最大送信試行上限 × 最大 DO 係数`）が `min(--do-budget, 40000)` を超える場合も、通信前に使い方エラー（終了コード 2）で拒否する。B1 の単条件実行は4条件合計では判定しない（合計と持ち越しは台帳で管理）。
- `--max-duration-seconds`（別名 `--duration-seconds`、既定 600）: 開始からの経過時間上限。超過で実行を打ち切り、リクエストも中断する。**最終応答の後にも期限・中断を再確認**してから完了する。
- `--max-requests`（既定は上記の計測必須分と並行余裕）: **再試行なし**の全送信試行回数の総上限。計測に必要な最小数（コールド2 + placement2 + `2*(warmup+pairs)` + 並行1本以上）に満たない指定は通信前に拒否する。
- 並行8本は計測分を予約した残りだけを使う。**計測途中で並行負荷の枠が尽きたら load=8 を維持できないため即時失敗**（`load_cap`）し、完了扱いにしない。**負荷リクエストがエラーになった場合も即時失敗**して新規送信を止める。
- **負荷の末尾中断分も `sent` と `usage` に数える。** 失敗時も不完全な JSON は判定に流さない（`--out` にも書かない）。エラー時は安全な送信済件数だけを `error.sent` と標準エラーの `(sent=N)` に残し、台帳用に使えるようにする。
- `SIGINT` / `SIGTERM` で中断できる。進行中の fetch も中断し、終了コードは `SIGINT=130`、`SIGTERM=143`。期間超過・上限超過・HTTP エラーなどは終了コード 1、使い方・設定誤りは 2。
- **サーバー時間の厳密検査**: すべての probe 応答（コールド・暖機・計測の全対・負荷）に有効な `x-shirokuma-server-ms` が必要。空・負数・非数・欠落は失敗。JSON 本文に `__server_ms` を入れた偽装も失敗する。placement は応答が不正（`account.colo` / `gate.colo` 欠落など）または HTTP エラーなら失敗する。サーバー p95 はヘッダーの 3 桁精度を維持し、20.004 を 20.00 に丸めない。
- **エラー出力に秘密を出さない**: エラーメッセージにレスポンス本文・リダイレクト先 URL・生のネットワーク例外・トークンを含めない。SQL トークン・Access トークン・クライアント秘密は JSON 出力からも `[REDACTED]` に置換する。トークンを引数や環境ファイルから読むことはない。トークンは短期の正規ログイン済みセッションから取得し、使用後は環境から消す。

```bash
# 正規ログイン（Cookie セッション）の後、観測専用トークンを発行して環境変数へ
# POST /v1/sessions に X-Shirokuma-Observation: 1 を付ける。値は履歴に残さない。
# 30分は観測APIだけの制約。同一トークンで通常SQLセッションの権限は自動消滅しない。
# 測定後は当該セッションも明示失効させる。
read -rs SHIROKUMA_SQL_SESSION_TOKEN && export SHIROKUMA_SQL_SESSION_TOKEN
export SHIROKUMA_EDGE_URL='https://<固定オリジン>'
# B1 縮小案の単条件（正式扱いではない。複数回は40,000の持ち越しを台帳で管理）
# 50対・warmup5・load0・上限120・最大DO 1200
node apps/edge/scripts/observation-probe.mjs --execute --load 0 --pairs 50 --warmup 5 \
  --label b1-50-alone --warehouse-id <32桁hex> \
  --max-duration-seconds 600 --max-requests 120 --do-budget 1200 \
  --out target/edge-observation/<ts>-b1-50-alone.json
# 100対・warmup5・load8・上限2400・最大DO 24000
node apps/edge/scripts/observation-probe.mjs --execute --load 8 --pairs 100 --warmup 5 \
  --label b1-100-load --warehouse-id <32桁hex> \
  --max-duration-seconds 600 --max-requests 2400 --do-budget 24000 \
  --out target/edge-observation/<ts>-b1-100-load.json
unset SHIROKUMA_SQL_SESSION_TOKEN
```

- B1 の両例は単条件の予算内（1,200 と 24,000）なので `--execute` の事前判定を通る。ただし正式指標ではない。B2 の4条件本測定は `--estimate` の4条件合計・`production_feasible` で別途判定する。
- B2 で既定係数 10 のまま `--execute --pairs 1000 --warmup 100 --max-requests 39452 --do-budget 394520` のような指定をすると、`--do-budget` 自体が 40,000 超のため通信前に拒否される。`--do-budget` は 40,000 以下にし、4条件合計は `--estimate` で確認する。
- 測定結果（`results[]`）は旧 `authz-probe.mjs` 互換の `path:2`、`pairs`、`server.added_ms.{p50,p95,p99}`、`added_ms` などを持ち、`load`、`load_stats`、`placement`（`account.colo` / `gate.colo`）、`cold_ms`、`base`、必須の `started_at` と `at`（終了時刻）を記録する。追加で `limits`・`usage`（DO 係数からの使用量と最大 DO 見積もり）・`formal` を含む。
- 並行8本は `load: 8`、`load_stats.errors: 0`、`load_stats.requests > 0`、かつ上限先着なしを満たす必要がある。既存の `scripts/stage3b-observe.mjs` はこの JSON を `probes/*.json` などからそのまま読める（朝夜の JST 時刻、HTTPS の非ローカル origin、path 2 の `server.added_ms.p95`、単独20ms以下・並行8本50ms以下、配置 colo を判定）。

## 4. ローカル確認

モック fetch を使い、外部通信なしで確認する。テストファイルは `vitest` を import する `.mjs` で、`apps/edge` の Vitest から実行する。

```bash
pnpm --dir apps/edge exec vitest run scripts/observation-probe.test.mjs
```

テストは、無指定のオフライン動作と秘密非表示、`lho.<unix-ms>.<token>` のトークン型検査、DO 係数（有限かつ1以上、端数・0・非数拒否）からの使用量・最大 DO 見積もり（上限×最大係数、再試行なし、4万の DO 暫定枠、明示予算、`fits_request_cap`、`formal`、不完全条件での本番不可）、B1 縮小案の2ケース（50対・warmup5・load0・上限120・予算1200 と 100対・warmup5・load8・上限2400・予算24000）の実行成功、`--do-budget` 40,000超の事前拒否、50/100 対の非正式扱い、固定 HTTPS オリジン・リダイレクト拒否・固定 probe/placement 本文、並行8本の枠切れ・負荷エラー即時失敗と末尾中断分の計上、`x-shirokuma-server-ms` の空・負数・非数・偽装・placement 不備の失敗、サーバー p95 の 3 桁精度（20.004 を丸めない）、最終応答後の期限・中断確認と `started_at` / `at`、エラー時の本文/URL/秘密非表示と `sent`、期間上限と中断、既存 `stage3b-observe` の p95 検証器互換を確認する。
