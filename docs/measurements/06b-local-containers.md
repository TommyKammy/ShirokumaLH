# 06b Containersの起動と停止（ローカル）

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画06b（ローカルで確かめる範囲） |
| 日時 | 2026-11-30 |
| 版 | ShirokumaLHのこのブランチ（計画03のエンジン）、DataFusion 54.2.0、iceberg-rust 0.11.0、wrangler 4.168.0、`@cloudflare/workers-types` 5.20261127.1、zig 0.17.1、cargo-zigbuild 0.24.1、Docker 29.2.0、Colima 0.9.1 |
| 環境 | ローカル。Colimaのプロファイル `shirokumalh`（`--vm-type vz --vz-rosetta`、4 CPU、8 GiB）。`linux/amd64` はRosettaで動かす |
| 対象 | `apps/warehouse`（Worker、ウェアハウスDO、Budget DO）、`apps/warehouse/container`（エンジンのイメージ） |
| 条件 | エンジンはカタログなし（`SHIROKUMA_CATALOG_URI` を渡さない。`/healthz` だけに答える）。【本番】の測定は行っていない |

## 結果

**ローカルの受け入れ条件はすべて合格**。

| 条件 | 結果 |
|---|---|
| `wrangler dev` 上でDOからContainerを起動・停止できる | 合格。起動（`POST /v1/warehouses/WH1/start?size=lite`）→ エンジンへの転送（`/engine/healthz` が `ok`）→ 停止（`destroy()`）を5回繰り返し、毎回Containerが消えた |
| イメージが100 MB未満 | 合格。非圧縮 約95.9 MB（バイナリ 95,822,112 バイト、`FROM scratch`）、圧縮 36.9 MB |
| Budget DOの規則がテストで確かめられている | 合格。`apps/warehouse/test`（31本）と `crates/server/tests/lifetime.rs`。下記の対応表 |

### ローカルの値（参考。合否には使わない）

| 項目 | 値 |
|---|---|
| ビルド（`--profile container`、fat LTO、開発機のM系CPU） | 約7〜9分 |
| 起動の要求の応答（DOの許可 → 起動 → `/healthz` が返るまで。5回） | 0.613、0.326、0.330、0.339、0.336秒（中央値 0.336秒。1回目はイメージの読み込みを含む） |
| 停止の要求の応答（`destroy()`。5回） | 0.031、0.032、0.029、0.033、0.031秒 |
| 連続稼働の上限（`MAX_RUN_SECONDS=45`）からの停止 | 起動から46秒で消えた（alarmの `destroy()`、終了コード137） |
| 停止スイッチ（`POST /v1/budget/halt`）からの停止 | 61秒（次の報告で `destroy()`。報告の間隔は60秒） |

### wrangler dev で確かめた規則

| 規則 | 確かめ方 | 結果 |
|---|---|---|
| 動いていないウェアハウスへの要求で、Containerを起動しない | 起動の前に `/engine/healthz` | 409 `not_running` |
| 同時稼働1 | WH1の稼働中にWH2を起動 | 403 `concurrency_limit` |
| 種別の許可リスト | `standard-4`（`ALLOW_LARGE_INSTANCE=0`） | 403 `instance_type_not_allowed` |
| 停止スイッチ | 稼働中に入れる／入れたまま起動 | 61秒で停止／403 `halted` |
| 連続稼働の上限 | `MAX_RUN_SECONDS=45` | 46秒で停止。台帳の稼働が閉じた |
| `--max-lifetime` | ウェアハウスDOが `/shirokuma-server --max-lifetime <秒>` で起動。秒数は、台帳の `expiresAt`（許可の時刻＋15分＋余裕5分）までの残りから30秒を引いた値（Containerの用意と時計のずれの分。許可の応答が遅れても、台帳が稼働を数えなくなった後までエンジンが動かない）。1分未満しか残らなければ起動しない | `docker ps` で確認（検証時は1200秒をそのまま渡す版。レビューを受けて変更し、単体テストで確認） |

### テストで確かめた規則（`pnpm --filter @shirokumalh/warehouse test`）

| 規則 | テスト |
|---|---|
| 拒否: 種別（`standard-4` は `ALLOW_LARGE_INSTANCE=1` のときだけ）、同時稼働、停止スイッチ（変数と台帳）、月の累計（無料分の80%＋2ドル。新しい稼働が寿命まで動いた場合で判定） | `budget.test.ts`「起動の許可」「月の累計」 |
| fail closed: 台帳を読めない・書けないと起動を拒否。走っている稼働も、台帳を読めなければ止める。Budget DOと通信できなければ、ウェアハウスDOは起動せず、走っていれば `destroy()` する | `budget.test.ts`「fail closed」、`controller.test.ts` |
| 連続稼働の上限: 15分（06cの設定では90分）でalarmから `destroy()` し、台帳に停止を書く。古い稼働のalarmは新しい稼働を止めない | `controller.test.ts`「ウェアハウスDOの停止」、`budget.test.ts`「連続稼働の上限と停止」 |
| 終了の通知の取りこぼし: 寿命（`expiresAt`）を過ぎた稼働は同時稼働にも累計にも数えない。次の報告で台帳に停止を書く | `budget.test.ts`、`controller.test.ts` |
| `--max-lifetime`: 処理中の要求を待たずに終了する。シグナルではグレースフルに止まる | `crates/server/tests/lifetime.rs` |

## 決めたこと

### サイズの指定方法（仕様書 §6.2）: 1つのクラスで、起動時に指定する

scheduling policyを `durable_object` にすると、wrangler 4.168.0は `containers[]` の `image`・`image_build_context`・`instance_type` を拒否する（使えるのは `name`・`class_name`・`scheduling_policy`・`images` などだけ）。インスタンス種別とイメージは、Durable Objectから `ctx.container.start({ image: ctx.container.images.engine, instance })` で起動のたびに渡す。サイズごとにクラスを分ける方式は、この方式では作れない（種別をクラスに固定できない）ので、1つのクラス `Warehouse` に決めた。サイズの許可はBudget DOが起動の前に判定する。

### `@cloudflare/containers` を使わない

`@cloudflare/containers` 0.3.7（最新）の `start()` は `image` と `instance` を渡せないので、`durable_object` の方式のContainerを起動できない。ウェアハウスDOは `DurableObject` から直接 `ctx.container` を使う。あわせて次の利点がある。

- このライブラリの `fetch()`・`containerFetch()` は、止まっているContainerを要求で自動起動する。Budget DOを通らない起動を作らないために、どのみち置き換える必要があった。
- alarmを自分で持てる（ライブラリはalarmを使い、`schedule()` の利用を勧めている）。連続稼働の上限と報告の予定をストレージに置き、alarmで実行する。
- アイドル停止は `ctx.container.setInactivityTimeout(60000)`（`sleepAfter` 60秒の代わり）。**2026-12-02に、これが効いていなかったことが分かった**（下の「追記」）。

### エンジンの終了コードは、寿命による終了でも0にする

ローカルのContainers（workerd）は、Containerを `restart=on-failure`（回数の上限なし）で起動する。0以外で終わったContainerはDockerに再起動され続ける（引数の誤りで終了コード2になったContainerが、`destroy()` の後も `Restarting` のまま残った）。寿命で終わったContainerが再起動されると、寿命の意味がなくなるので、`--max-lifetime` による終了も0にし、理由はログ（`max lifetime reached`）で区別する。`--restart on-failure` で終了コード0なら再起動されないことを `docker run` で確かめた。本番での再起動の方針は文書から読めない（【本番】で確かめる）。

### イメージ

- `ctx.container.start({ entrypoint })` は、イメージの `ENTRYPOINT` ではなく `CMD` を置き換える（`ENTRYPOINT ["/shirokuma-server"]` だと `/shirokuma-server /shirokuma-server --max-lifetime …` になった）。イメージには `ENTRYPOINT` を置かず、`CMD ["/shirokuma-server", "--max-lifetime", "1200"]` にした。DOを通らずに起動されても20分で終わる。
- エンジンはPID 1で動くので、SIGTERMを明示的に受ける（受けないとSIGTERMが無視される）。
- 静的リンクの既定の `release`（strip済み）では144.7 MBで、100 MBを超えた。`[profile.container]`（fat LTO、`codegen-units = 1`、`strip = "symbols"`）で95.8 MBにした。最適化の水準（`opt-level = 3`）とpanicの巻き戻しは残した（1本のクエリのpanicでサーバーを落とさない）。
- **余裕は約4%しかない。** DataFusionの既定の機能（圧縮のコーデック、暗号の関数など）は `iceberg-datafusion` が有効にするので、こちらでは外せない。超えそうになったら、`opt-level = "s"`、`panic = "abort"`（`.eh_frame` などで約22 MB）、`iceberg-datafusion` の既定の機能を外す修正、の順に検討する。CIの `container` ジョブが100 MB（非圧縮）を超えたら失敗する。

### その他

- `tools/container-smoke`（計画01）は消した。
- `wrangler.jsonc` に `preview_urls: false`、`workers_dev: false`、`limits.cpu_ms: 10000` を置いた。workers.devは本番の測定の期間だけ有効にし、Accessで守る。
- 月の累計はUTCの暦月で区切る。実際の請求期間の初日とはずれうるので、【本番】で請求画面の値と比べる。

## 追記（2026-12-02、本番の準備で見つけたこと）

### アイドル停止が効いていなかった

`setInactivityTimeout` は「DOが動いていない時間」を数える（Containerへの要求の有無ではない。Containersの文書）。wrangler dev で確かめた。

| 構成 | 結果 |
|---|---|
| 元の実装（Containerの終了を `ctx.waitUntil(container.monitor())` で待つ）、アイドル停止20秒 | 150秒たっても止まらない |
| `monitor()` を `waitUntil` なしで待つ | 150秒たっても止まらない |
| `monitor()` を待たない、アイドル停止20秒 | 約20秒で止まる |
| 直した実装（`monitor()` を待たない、報告90秒）、アイドル停止60秒 | 61秒で止まり、次の報告で台帳が閉じた |

`monitor()` の終了を待っている間はDOが動いているとみなされ、アイドル停止が始まらない。これまではアイドル停止が効かず、要求が止まっても連続稼働の上限（15分）まで動いていたことになる。直したこと:

- **Containerの終了を `monitor()` で待たない。** 台帳の稼働は、止めた側（停止の要求、連続稼働の上限、報告での停止）が閉じる。Containerが自分で止まった場合（アイドル停止、寿命、異常終了）は、次の報告のalarmが `running` を見て閉じる。台帳が閉じるのが最大で報告の間隔だけ遅れるが、累計は多めに数えるので費用の側には安全。
- **報告の間隔をアイドル停止より長くする**（アイドル停止＋30秒。既定90秒）。alarmもDOを動かすので、報告の間隔がアイドル停止以下だと、alarmのたびにアイドルの時間が数え直され、止まらない。停止スイッチが効くまでの時間は最大90秒になった。
- **DOが作り直されたら、アイドル停止の時間を設定し直す**（設定はDOの作り直しで消える。文書の指示）。
- アイドル停止の秒は変数 `SLEEP_AFTER_SECONDS` で変えられる（測定用）。

### その他

- `basic` は `durable_object` の方式では起動時に受け付けられない（文書の Scheduling Policy。`lite`・`standard-1`〜`standard-4` とカスタム）。許可リストから外した。
- 制御のAPIに `Authorization: Bearer <CONTROL_TOKEN>`（secret）を求める。未設定なら、すべて401（fail closed）。DOとContainerに触れる前に断る。
- スナップショット（`snapshotContainer()`、公開ベータ）からの起動を足した（`POST /snapshot`、`POST /start?from=snapshot`）。wrangler dev で動いた（参考値: 作成 約50 ms・37 MB、起動 約0.33秒。コールドは2回目以降 約0.31秒）。

## ローカルでは確かめられないこと（【本番】）

- インスタンス種別: ローカルでは `instance` を変えてもContainerの資源の制限は変わらない（`lite` も `standard-1` も、Dockerの `Memory`・`NanoCpus` は0）。種別ごとの資源と課金は本番で確かめる。
- 計画01の記録どおり、ローカルのContainerは `SYS_ADMIN` と `/dev/fuse` 付きで起動される。
- 本番でContainerが0以外で終わったときに再起動されるか。
- コールド起動、待機インスタンスからの応答開始、スナップショットからの起動の時間。アイドル時と待機プールの費用。
- ContainerからR2への読み込みが通信量（500 GBまで無料）に数えられるか（cost-guard §3.4）。06bの本番で少量を読み、請求画面で確かめてから06cに進む。

**本番でContainersを起動する前に、必ず開発者の了承を得る。**

## 再現の手順

```bash
brew install zig cargo-zigbuild
rustup target add x86_64-unknown-linux-musl
pnpm --filter @shirokumalh/warehouse build:engine   # apps/warehouse/container/shirokuma-server
export DOCKER_HOST="unix://$HOME/.colima/shirokumalh/docker.sock"
cd apps/warehouse
token="$(openssl rand -hex 32)"   # 制御のAPIは Bearer のトークンを求める（2026-12-02に追加。未設定なら401）
npx wrangler dev --var MAX_RUN_SECONDS:45 --var LIFETIME_MARGIN_SECONDS:30 --var "CONTROL_TOKEN:$token"
auth=(-H "Authorization: Bearer $token")
curl "${auth[@]}" -X POST 'http://localhost:8787/v1/warehouses/WH1/start?size=lite'
curl "${auth[@]}" http://localhost:8787/v1/warehouses/WH1/engine/healthz
curl "${auth[@]}" http://localhost:8787/v1/budget
curl "${auth[@]}" -X POST http://localhost:8787/v1/warehouses/WH1/stop
```
