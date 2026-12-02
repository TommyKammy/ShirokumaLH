# 計画07【本番】エッジの認可の遅延を Cloudflare で測る手順書

段階0の計画07の本番の確認（`docs/plans/stage-0.md` の「計画07の測定方法」、[ローカルの記録](../measurements/07-edge-authz-local.md)）。
エッジ（`apps/edge`、Worker `shirokumalh-edge`）を workers.dev にデプロイし、手元（日本）から `authz-probe.mjs` で、
判定と版の照合を入れた要求と外した要求の**対にした差**を測る。

| 経路 | 入れた側（with） | 外した側（without） |
|---|---|---|
| (1) エッジ → Account DO | `SHOW DATABASES` を Account DO で判定して答える | Account DO への `ping`（判定なし） |
| (2) エッジ → ウェアハウスのDO → Account DOでの照合 → 実行開始の直前 | ウェアハウスのDOが写しを Account DO の版まで追いつかせ、`SELECT 1` を束縛する | ウェアハウスのDOがすぐに返す（Account DOへの往復なし） |

経路(2)は、エンジンに送る直前で止まる（`probe`）。**Containerは起動しない。**

## 測る組み合わせ

| 軸 | 値 |
|---|---|
| 配置 | **近い**（`--placement near`: Account DO を `apac`、ウェアハウスのDOを `apac`）と、**遠い**（`--placement far`: Account DO を `enam`（北米東部）、ウェアハウスのDOを `apac`） |
| 負荷 | 単独と、並行8本（`SHOW DATABASES` と経路(2)の照合を別のセッションから流し続ける） |
| 時間帯 | 日本時間の朝（9時ごろ）・午後（15時ごろ）・夜（23時ごろ） |
| 試行 | 各組み合わせで、各経路1,000対（暖機100対） |

- 配置のヒントはベストエフォートなので、`POST /v1/dev/placement` の実際の場所（colo）を結果に残す（`authz-probe.mjs` が自動で記録する）。
  - エッジの colo: Workerが要求を受けた場所（手元に近い拠点）。
  - Account DO・ウェアハウスのDOの colo: DOからの外向きの要求が出る拠点。
- DOの配置は最初に作られたときに決まり、その後は動かない。そのため、配置ごとに Account DO の名前を変える（`account-<tag>-apac`、`account-<tag>-enam`）。
  - デプロイし直して配置を切り替えても、同じタグなら同じDOに戻る。
  - ウェアハウスのDOは測定ごとに新しく作る（`BENCH_<時刻>`）。最初の照合の時間（DOの作成と core.wasm のインスタンス化を含む）を `cold_ms` に記録する。

## 合否（「計画07の測定方法」）

- **合格**: 近い配置で、経路(1)・(2)とも、加わる時間のp95が10ミリ秒以下。
- 遠い配置での値は記録し、推奨の配置の条件として利用者向けの文書に書く。
- 経路(2)で10ミリ秒が現実的でなければ、目標を見直す（正しさの条件は見直さない）。
- 時間は手元から測る。対にした差では、手元とエッジの間の往復の平均は打ち消されるが、ゆらぎは残る。p95はその分だけ大きめに出る（安全側）。

## 0. 了承が要る操作（実行の前に、開発者に確かめる）

| 操作 | 内容 | 費用の見込み |
|---|---|---|
| D1 の作成 | Better Auth の保存先 `shirokumalh-auth`（計画08でも使う）。測定では使わないが、Worker の起動に要る | なし（無料枠） |
| **デプロイ（近い・遠い）** | `apps/edge/scripts/deploy-measure.sh --placement near|far`。workers.dev を開ける（Cloudflare Access の後ろ）。測定の間だけ開発用の入口（`ALLOW_DEV_SESSIONS=1`、`FIRST_ADMIN=dev`）を開ける | なし |
| 測定 | 1回の `measure-authz.sh` で、Worker の要求が数万（並行負荷の分が大半）、DO の要求が同程度 | Workers Paid の含まれる量（Workers 1,000万要求／月、DO 100万要求／月と40万GB秒）の内の見込み。DO の要求が100万を超えると 0.15ドル／100万 |
| 後片付け | `deploy-measure.sh --close`（workers.dev を閉じ、開発用の入口を止める）。Worker・DO・D1 は計画08・09で使うので残す | なし |

## 1. ローカルで確かめる（費用なし）

```bash
apps/edge/scripts/build-core.sh
cd apps/edge && npx wrangler dev --env dev --port 8799 --var ACCOUNT_INSTANCE:account-rehearsal &
SHIROKUMA_EDGE_URL=http://127.0.0.1:8799 PAIRS=200 WARMUP=20 LOAD=4 apps/edge/scripts/measure-authz.sh rehearsal
apps/edge/scripts/deploy-measure.sh --placement near --dry-run    # 生成する設定を見るだけ
```

予行（2026-12-02、開発機の wrangler dev）では、単独で経路(1) p95 1.1 ms・経路(2) p95 2.4 ms だった（DOは同じプロセス）。並行4本では、手元の workerd の CPU を取り合うので大きくなる（参考値）。

## 2. デプロイして測る

```bash
wrangler whoami                                          # ログインしていなければ wrangler login
apps/edge/scripts/build-core.sh
apps/edge/scripts/deploy-measure.sh --placement near --tag t1
cloudflared access login "$(sed -n 's/^SHIROKUMA_EDGE_URL=//p' ~/.config/shirokumalh/edge.env)"
apps/edge/scripts/measure-authz.sh near-morning          # 単独と並行8本
apps/edge/scripts/deploy-measure.sh --placement far --tag t1
apps/edge/scripts/measure-authz.sh far-morning
# 午後・夜に、同じタグで near・far を繰り返す（near-afternoon、far-night など）
```

- 結果は `target/edge-authz/<時刻>-<label>-{alone,load}.json`。`placement` の colo が期待と違えば（例えば far の Account DO が北米でない）、そのまま記録する。
- 遠い配置の経路(1)は、入れた側も外した側も Account DO まで往復するので、1回の測定に数分かかる。
- 止めたいときは、`deploy-measure.sh --close`。

## 3. 記録と後片付け

- 結果は `docs/measurements/07-edge-authz-production.md` に書く。書く内容は次のとおり。
  - 配置・負荷・時間帯ごとの p50・p95・p99。
  - 実際の colo。
  - コールドの時間（新しいウェアハウスのDOの最初の照合）。
  - 合否。
- `apps/edge/scripts/deploy-measure.sh --close` で workers.dev を閉じる。
- 請求の画面で、Workers と Durable Objects の要求数・時間を確かめる。
