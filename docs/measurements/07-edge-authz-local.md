# 07 エッジのcore.wasmと権限の一貫性（ローカル）

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画07（ローカルで確かめる範囲: 契約テストと、`SHOW TABLES`・`CREATE ROLE`・`GRANT` でウェアハウスが起きないこと） |
| 日時 | 2026-12-01 |
| 版 | ブランチ `feat/stage0-07-edge-authz`。rustc（`rust-toolchain.toml` の stable）、wrangler 4.168、workerd（wrangler同梱）、Node 22、vitest 5.1.2、Hono 4.13 |
| 環境 | ローカル。Apple M3 Ultra（32コア、512 GiB）、macOS 27.2.1。契約テストはNodeのプロセス内、遅延の参考値は `wrangler dev`（workerd） |
| 対象 | `crates/adapters/cloudflare`（core.wasm）、`apps/edge`（Account DO、ウェアハウスのDO、振り分け） |
| 条件 | 遅延は「計画07の測定方法」の対にした差を、ローカルで1,000対（暖機100対）。DOは同じプロセスの中にあるので、配置の違いは測っていない。時間は参考値で、合否に使わない。【本番】の測定は行っていない |

## 結果

**合格**（ローカルの範囲）。契約テスト23件（`apps/edge/test/authz.test.ts`、`app.test.ts`）と、写しの決定性のテスト6件（`crates/adapters/cloudflare/tests/replica.rs`）が通る。

| 受け入れ条件 | 結果 | テスト |
|---|---|---|
| `REVOKE` が成功を返した直後に始めた文が、Containerに届く前に拒否される | 合格 | `REVOKEが成功を返した直後に…` |
| キューで待っている文 | 合格。同時実行の枠を待った文、Containerの起動を待った文のどちらも、待った後の版で判定され、エンジンに届かない | `同時実行の枠を待っている文…`、`Containerの起動を待っている文…` |
| 別のウェアハウスの文 | 合格。取り消し前の版で追いついていたWH2の写しも、次の文で追いついて拒否する | `別のウェアハウスの文も…` |
| 既存のセッションの文 | 合格。主ロールを取り消されたセッションの次の文は `OBJECT_NOT_FOUND` | `既存のセッションの文は…` |
| ポリシーの変更 | 合格。マスキングポリシーの割り当ての後の文は、束縛にマスクが入る | `ポリシーの変更は…` |
| 権限の正本と通信できない場合は拒否 | 合格。接続の失敗も、応答がない（時間切れ）場合も `AUTHORIZATION_UNAVAILABLE`（503）。古い写しで許可しない | `権限の正本と通信できなければ…` |
| `SHOW TABLES` と `CREATE ROLE`・`GRANT` でウェアハウスが起動しない | 合格。ウェアハウスのDOへの呼び出しが0回 | `SHOW TABLES・CREATE ROLE・GRANT では…` |
| 版の組の固定と取り直し（WHを使わない `SHOW`） | 合格。1つの同期的な処理で判定と実行を行い、応答に版を返す | `SHOWは1つの版で答える` |
| 版の組の固定と取り直し（対象とマッピングテーブルをまたぐ読み取り） | 合格。記録を1件ずつ取る設定で、取得の途中に行アクセスポリシーを付けると、写しは最新の版まで取り直し、ポリシーとマッピングテーブルの束縛が同じ版から作られる | `取得中に版が進んだら取り直し…` |

`wrangler dev`（workerd）でも、Account DO（DOのSQLiteに記録）、core.wasmのimport、制御プレーンの文の振り分け、構文の誤りの早期の拒否が動くことを確かめた。

**本物のContainerまでの経路**（`wrangler dev` を2つ。`apps/warehouse` は計画06bの手順でColimaのDockerを使う）: 利用者BOB（ロール `R`、ウェアハウス `E2E` の `USAGE`）の `SELECT 1` が、エッジ → ウェアハウスのDO（版18で照合と束縛）→ Warehouse DOがContainerを起動 → エンジンの `POST /v1/statements` に届いた（エンジンは `catalog_not_configured` を返した。06bのイメージはカタログなし・外部への通信なしで起動するため。ここではエンジンに届くことだけを見る）。続けて管理者が `REVOKE USAGE ON WAREHOUSE e2e FROM ROLE r` を実行すると、BOBの次の文はウェアハウスのDOで拒否され（`NO_CURRENT_WAREHOUSE`。使えるウェアハウスがない）、エンジンには届かなかった。最後に `POST /v1/warehouses/E2E/stop` でContainerを止め、残っていないことを確かめた。

## 作ったもの

- **core.wasm**（`crates/adapters/cloudflare`）: コアとSQL面（パース・振り分け・束縛）を1つのwasmにまとめた（`wasm32-unknown-unknown`、4.4 MB、gzipで約1 MB。importは0個）。計画の「core.wasmとsql.wasm」は、分けると権限の判定と束縛が別々の状態を持つので、1つにした。JSとはJSONの要求と応答だけで受け渡す（`shirokuma_alloc`・`shirokuma_call`・`shirokuma_free`）。wasm-bindgenは使わない（CIに道具を足さず、WorkersとNodeで同じに読み込める）。この crate だけ `unsafe_code` を `deny` にして、wasmの入口（`ffi.rs`）で許す。
- **記録（Entry）と権限の版**: Account DOは状態を変えた記録だけを順にSQLiteへ書く。記録の数が権限の版。記録はコマンドの再実行で、時刻とIDの種を記録に含めるので、同じ記録を同じ順に適用すれば同じ状態になる（写しの決定性のテスト）。読むだけの文（`SHOW`）は記録しない。
- **Account DO**（`apps/edge/src/account`）: 制御プレーンの文は、wasmの呼び出しと記録の書き込みをawaitなしで行う。DOは同期的な処理の間に別の要求を進めないので、判定・実行・永続化が1つの単位になり、応答は永続化の後に返る（output gate）。`CREATE TABLE` は「認可と意図の永続化」→ エンジンでIceberg側を作る →「公開（確かめ直し）」に分けた（仕様書 §4.3の13）。Iceberg側を作るためにContainerを起こす前に、セッションのウェアハウスの `USAGE` をウェアハウスの文と同じ判定で確かめ、使えなければ公開せずに放棄する。
- **ウェアハウスのDO**（`apps/edge/src/warehouse`）: 文を、(1) 同時実行の枠（キュー）→ (2) Containerの起動 → (3) 認可の確定 → (4) エンジンへの送信、の順に進め、(3)と(4)の間にawaitを挟まない。(3)では写し（core.wasm）をAccount DOの記録で追いつかせてから束縛する。照合の要求は、待っている文がすべて門に着いた後で送るので、`REVOKE` が成功を返した後に着いた文は必ず取り消し後の版で判定される。待っている文はまとめて1回の照合で判定し、写しの更新と判定は1つのループだけが行う（DOが外部I/Oを待つ間に別の要求が割り込んでも、写しと判定がずれない）。Containerを起こす前にも確かめる: 手元の写しで束縛が通れば起こし、通らない・写しがない場合は照合した版で確かめてから起こす。知らないセッションや権限のない文ではContainerを起こさない（写しが古いと、取り消された直後の文で一度起こすことはあるが、起動の後の照合で拒否する）。Containerの起動・停止と費用の抑制は計画06bの Warehouse DO（`apps/warehouse`）に任せる。
- **振り分け**（`apps/edge/src/app.ts`）: エッジのcore.wasmでパースし、制御プレーンの文はAccount DOへ、ウェアハウスの文はセッションのウェアハウスのDOへ送る。エッジは構文の誤りを早く断るだけで、許可の判定はしない。ウェアハウスの名前は、利用者が前の応答で知った値を使い（なければAccount DOに聞く）、ウェアハウスのDOが写しのセッションと照らし合わせて違えば送り直させる。
- **エラーコード**: `AUTHORIZATION_UNAVAILABLE`（SQLSTATE `08006`、HTTP 503）を加えた（仕様書 §10.3）。エッジがAccount DOにセッションのウェアハウスを聞く問い合わせも、5秒で打ち切り、通信の失敗と同じくこのコードで拒否する。
- **ヘッダーの名前**: ウェアハウス名（引用符付きの識別子では日本語なども使える）は、パーセント符号化してヘッダーに入れる（`x-shirokuma-warehouse`・`x-shirokuma-redirect`。apps/warehouse も同じ規則で戻す）。
- **開発用の入口**: `POST /v1/sessions`（利用者の名前でセッションを開く）と `POST /v1/dev/users`（コアの登録待ちを通して利用者を作る）。`ALLOW_DEV_SESSIONS=1`（`wrangler dev --env dev`）のときだけ使える。計画08の認証に置き換える。セッションの鍵はトークンのSHA-256で、DOの記録にトークンそのものは残さない。

## 遅延の参考値（wrangler dev）

`apps/edge/scripts/authz-probe.mjs`（「計画07の測定方法」のクライアント。対の中の順番はランダム）。経路(2)の文は `SELECT 1`（テーブルの束縛はない。ウェアハウスの `USAGE` とロールの集合の判定は通る）。

| 経路 | 加わる時間 p50 | p95 | p99 | 入れた側のp50 | 外した側のp50 |
|---|---:|---:|---:|---:|---:|
| (1) エッジ → Account DO（`SHOW DATABASES`） | 0.14 ms | 1.20 ms | 2.18 ms | 1.72 ms | 1.57 ms |
| (2) エッジ → ウェアハウスのDO → Account DOで照合 → 実行開始の直前 | 0.57 ms | 2.52 ms | 4.91 ms | 2.11 ms | 1.52 ms |

DOが同じプロセスにあるので、DO間の往復の網の遅延は入っていない。本番では、経路(2)の照合の往復（ウェアハウスのDO → Account DO）が支配的になる見込み。

## 大きいカタログ（参考値、Node）

`SHIROKUMA_AUTHZ_SCALE=1 npx vitest run test/scale.test.ts --disableConsoleIntercept`。10スキーマ×100テーブル、テーブルごとに `SELECT` の付与（計3,026件の記録）。

| 処理 | 時間 |
|---|---:|
| 1回の変更（`GRANT` か `REVOKE`。記録の書き込みを含む）p50 | 0.68 ms |
| 同 最大（50回） | 1.47 ms |
| Account DOの作り直し（3,026件の再適用） | 576 ms |
| 新しいウェアハウスのDOの最初の文（写しの作成を含む） | 586 ms |
| 2本目以降の文 | 0.77 ms |

計画02の宿題（カタログが大きいときの1回の変更の時間）は、1,000テーブルで約0.7 msで、複製をやめる必要はまだない。一方、作り直しの時間は記録の数に比例する（3,000件で約0.6秒）。DOが立ち直るたび・新しいウェアハウスのDOの最初の文で払うので、段階1で記録の圧縮（ある版の状態の保存と、それ以降の記録だけの再適用）を入れる。状態の保存にはコアのカタログの直列化が要る（コアはゼロ依存なので、自前で書く）。

## 分かったこと・決めたこと

- **写しは記録の再適用で作る**。コアに直列化を入れずに、正本と同じ判定を写しで行える。代わりに、正本と写しは同じ版のcore.wasmで動かす必要がある（版の違うコアでは同じ記録の結果が変わり得る）。デプロイの途中で版が混ざらないように、段階1で記録にコアの版を入れ、写しの版が違えば照合を断る（拒否する）ようにする。
- **ユーザーはまだSQLで作れない**（`CREATE USER` は段階1A）。初期の管理者しかいないと、セカンダリロール（既定はALL）にACCOUNTADMINが入り、取り消しの検証にならない。開発用の記録（`dev_create_user`）で、コアの登録待ちを通して利用者を作る。
- **CREATE WAREHOUSE はセッションのウェアハウスを変える**（Snowflakeと同じ）。直後の `USE WAREHOUSE` は状態を変えないので、記録も版も増えない。
- **ウェアハウスのサイズ**: 段階0では、ウェアハウスのDOはサイズにかかわらず最小のインスタンス（`lite`）でContainerを起こす。サイズとインスタンス種別の対応は段階1。
- **データベースのCLONE**（計画06aの宿題「作った各テーブルの公開の版の組をAccount DOで記録する」）: CLONEはまだSQLの制御プレーンにつながっていない（06aはエンジンの調整役まで）。CLONEをAccount DOから呼ぶときに、テーブルごとの公開の記録を入れる（段階1）。
- **エッジのキャッシュ**: エッジのisolateはcore.wasmでパースと振り分けだけを行い、権限の情報を持たない（早期の拒否は構文の誤りだけ）。表示用のキャッシュは画面を作るときに入れる。

## 本番（07）に向けて

- `wrangler deploy` した2つのWorker（`shirokumalh-edge`、`shirokumalh-warehouse`）で、`authz-probe.mjs` を使い、DOが近い配置と遠い配置、単独と並行、時間帯を変えて1,000対ずつ測る（「計画07の測定方法」）。DOの実際の配置を記録する。手順は [production-07-edge.md](../ops/production-07-edge.md)。
- 測定の間だけ `ALLOW_DEV_SESSIONS=1` でデプロイし、Accessの後ろに置く（`docs/ops/cloudflare-cost-guard.md` §2）。経路(2)の測定はエンジンに送らないので、Containerは起きない。
- core.wasmは4.4 MB（gzipで約1 MB）。Workers Paidの上限（圧縮後10 MB）に収まる。DOとエッジのisolateがそれぞれwasmをインスタンス化する時間（コールドスタート）も記録する。

## 再現の手順

```bash
apps/edge/scripts/build-core.sh
cargo test -p shirokuma-adapters-cloudflare
pnpm --filter @shirokumalh/edge test
cd apps/edge && npx wrangler dev --env dev --port 8799
node apps/edge/scripts/authz-probe.mjs http://127.0.0.1:8799 --pairs 1000 --warmup 100
```
