# Cloudflareの費用の上限と、外部からのアクセスによる費用増への備え

| 項目 | 内容 |
|---|---|
| 対象 | 段階0の本番測定（計画06a〜09）で使うCloudflareのアカウント |
| 目標 | 請求を月額5ドル（Workers Paidの基本料）に収める。超過は計画06cのContainersで最大2ドルまでを許容する |
| 作成 | 2026-11-30。料金・機能は同日の公式ドキュメントに基づく（末尾の出典） |

## 1. 前提：上限で止められるものと止められないもの

| サービス | ShirokumaLHでの用途 | 金額の上限（Block usage） | 超過の主因 | Paidの無料分（月） |
|---|---|---|---|---|
| Workers | エッジ、MCP | **あり**（要求とCPU時間） | 大量の要求、CPUの暴走 | 1,000万要求、3,000万CPU ms |
| Durable Objects | Account DO、ウェアハウスDO、Containerの制御 | **あり**（要求、実行時間、SQLiteの行） | 起こしっぱなし、alarmのループ | 100万要求、40万GB秒、行の読み250億・書き5,000万 |
| **Containers** | ウェアハウスのエンジン | **なし** | 停止し忘れ、大きいインスタンス、エンジンの通信 | メモリ25 GiB時、CPU 375 vCPU分、ディスク200 GB時、通信500 GB（日本など） |
| R2 | データ、Iceberg | なし | Class A操作（書き込み・一覧）のループ | 10 GB月、Class A 100万、Class B 1,000万 |
| D1 | Better Authの保存先（計画08） | なし | 索引のない全件走査 | 行の読み250億・書き5,000万、5 GB |
| Queues・Workflows・Cron | オーケストレーション | 消費者とCronの起動はWorkersの上限で止まる | 再試行の無限ループ | Queues 100万操作、Workflows 50万ステップ |
| Workers Logs | 観測 | なし | 攻撃の要求がそのままログになる | 2,000万イベント（2026-12-01からObservabilityの料金体系へ移行） |
| Workers AI | 段階0では使わない | なし（1日1万Neuronを超えると失敗する） | — | 1日1万Neuron |

押さえておくこと。

- **WorkersとDurable ObjectsのBlock usageは、走っているContainerを止めない。** 止まるのは新しい呼び出し（HTTP、Cron、Queueの消費者、DOの呼び出し）だけで、ContainerのvCPU・メモリ・通信は上限の対象外。DOが止まると `sleepAfter` やalarmによる停止処理も動かない可能性がある。よってContainersには、Workers側とは**独立した**停止の仕組みが要る（§3）。
- 上限は「正確な請求の最大値」ではない。集計と停止に遅れがあり、止めている間も一部の料金は発生する（公式）。
- 上限に達するとHTTPの利用者にはエラー1103が返り、次の請求期間まで止まる。

### 上限値の推奨

通常の検証はWorkersとDOの無料分の1%にも届かない。超過が出るのは攻撃か暴走だけなので、上限を下げて早く止める。

| 設定 | 現在 | 推奨 |
|---|---|---|
| Workers のBlock usage | 2ドル | **0.5ドル**（80%で通知メール。`notification_email` を設定する） |
| Durable Objects のBlock usage | 2ドル | **0.5ドル** |
| Budget alerts（アカウント全体、通知のみ） | — | 2本。**5.5ドル**と**7ドル**。基本料を含めて判定するかが文書から読めないため、最初の請求期間で通知の届き方を確かめて調整する |

## 2. 外部からのアクセスによる費用増への備え

公開の入口を作らないことが最も効く。ShirokumaLHは段階0の間、利用者が開発者一人なので、すべての入口を認証の後ろに置く。

1. **workers.devとVersion URLを閉じるか、Accessで守る。**
   - エッジ（`apps/edge`）は `preview_urls: false` にした（`wrangler.jsonc`）。workers.devは測定のために残す場合、ダッシュボードの「Settings > Domains & Routes > workers.dev」でCloudflare Accessを有効にする（Zero Trustの無料枠、50ユーザーまで）。測定しない期間は `workers_dev: false` にしてデプロイする。ダッシュボードだけで無効にすると、次の `wrangler deploy` で戻る点に注意。
   - Durable ObjectsやContainersを持つWorkerにはVersion URLが作られない（公式）。
   - Accessの検査はCloudflareのエッジで行われ、拒否された要求はWorkerを起動しないので、Workersの料金も発生しない。
2. **Workerの中では、安い検査から順に行い、DO・D1・Containerに触れる前に拒否する。**
   順番: Accessのトークン（`Cf-Access-Jwt-Assertion`）の検証 → Rate Limitingバインディング（利用者ごと） → Account DO → ウェアハウスDO → Container。Rate Limitingバインディングの集計は拠点ごとの近似値なので、Containerの起動回数のような厳密な制限は§3のDOで行う。
3. **MCPとOAuth（計画08）。** OAuthの発行元はブラウザーから到達できる必要があるが、段階0ではAccessの内側に置き、CLIなどのクライアントにはAccessのサービストークンを持たせる。外部の利用者に公開するのは段階1以降に決める。
4. **R2は公開しない。** `r2.dev` の公開URLとカスタムドメインを有効にしない。Container内のエンジンが使うS3 APIのトークンは、検証用のバケットだけに絞り、読み書きの権限を分ける。
5. **CPU時間の上限。** エッジには `limits.cpu_ms: 10000`（既定は30秒）を設定し、1要求の暴走でかかるCPU時間を抑えた。計画07の測定で足りなければ値を上げる。
6. **Queues・Workflowsの再試行に上限を置く。** Queueの消費者は `max_retries` とdead letter queueを必ず設定する。Workflowsのステップは `retries.limit` を明示する。Cronは段階0で必要になるまで作らない。
7. **ログ。** Workers Logsは上限の対象外。攻撃の要求がログを増やすので、通常は `head_sampling_rate` を下げ（例: 0.1）、デバッグの時だけ1に戻す。
8. **後片付け。** 計画ごとの測定が終わったら `wrangler delete`、R2のバケットとD1の削除、Containerイメージの削除を行い、`docs/measurements/` に削除したことを記録する。

## 3. ContainersのCost Guard（計画06bで実装する）

ADR-0001の構成では、ウェアハウスのDurable ObjectがContainerの起動と停止を制御する。この経路に、アカウントで一つの**Budget DO**を挟む。製品としての費用の上限（同時に動くインスタンスの数・1日の実行時間・保存量。両ターゲットで同じ判定）は、別にアカウントの記録で持つ（仕様書 §6.4。計画1A-03のステップ4）。門はまずそちらの許可を求め、Budget DO はその後ろで、月の金額・連続稼働・インスタンス種別の安全網として残る。`durable_object` のscheduling policyは `max_instances` に対応しない（`default` は非推奨）ため、同時実行数もここで制限する。

### 3.1 構成

```
要求 → Access → Worker（Rate Limiting） → ウェアハウスDO
                                           │ 起動前に許可を得る（失敗したら起動しない: fail closed）
                                           ▼
                                      Budget DO（名前 "global" の1個）
                                        - 稼働の台帳（開始・停止・インスタンス種別）
                                        - 月の累計の見積もり（CPU使用率100%と仮定）
                                        - 同時稼働数、種別の許可リスト、停止スイッチ
                                           │ 許可
                                           ▼
                                      Container（エンジン）
                                        - 自分で寿命を数え、期限で終了する（独立した停止）
```

### 3.2 規則

| 規則 | 値（段階0の初期値） | 理由 |
|---|---|---|
| 許可するインスタンス種別 | `lite`・`standard-1`（`basic` は `durable_object` の方式では起動時に受け付けられないので外した。2026-12-02）。`standard-4` は計画06cの測定の間だけ、変数 `ALLOW_LARGE_INSTANCE=1` を付けたデプロイで許可する | 06cの合格条件が `standard-4` を求める。それ以外の時期に大きい種別が起動しないようにする |
| 同時稼働数 | 1（06cの「2〜4本の並行」は同じインスタンス内のクエリの並行として測る）。稼働はContainerのDOの名前で数え、ウェアハウスのDOはサイズごとに `<ウェアハウス>@<サイズ>` のDOを使う（1A-03のステップ3）。サイズの変更で2つ目を断られたら、門は前のサイズを止めてから起動する | 費用が稼働数に比例する |
| アイドル停止 | 60秒（段階0の判定条件の既定値。`setInactivityTimeout`）。Budget DOへの報告は90秒ごと（報告のalarmもアイドルの時間を数え直させるので、アイドル停止より長くする） | — |
| 1回の連続稼働の上限 | 通常15分、06cは90分。ウェアハウスDOのalarmで `destroy()` する | 継続的な要求があるとアイドル停止が効かない |
| 月の累計の上限 | 無料分の80%（メモリ20 GiB時、CPU 300 vCPU分、ディスク160 GB時）＋超過の許容額2ドル。超えたら新規の起動を拒否し、走っているものを止める | 誤差と停止の遅れに備える |
| 台帳に書けない・読めない時 | 起動を拒否する | fail closed |
| 解除 | 次の請求期間の初日に自動で、または手動の操作（`wrangler` から変数を変えて再デプロイ） | — |

### 3.3 Containerの中の独立した停止

WorkersやDOがBlock usageで止まっても、Containerは自分で終わるようにする。エンジンのサーバー（計画03）に `--max-lifetime <秒>` を持たせ、起動からその時間が経ったら、処理中のクエリを打ち切って終了する。ウェアハウスDOは起動時に、§3.2の連続稼働の上限に余裕を足した値（例: 15分なら20分）を渡す。これでDOが動かない間も、課金は最大でこの時間で止まる。

### 3.4 費用の見積もり（06cの `standard-4`）

| 項目 | 1時間あたり（CPU使用率100%） |
|---|---|
| CPU 4 vCPU × 0.072ドル | 0.288ドル |
| メモリ 12 GiB × 0.009ドル | 0.108ドル |
| ディスク 20 GB × 0.000252ドル | 0.005ドル |
| 合計 | 約0.40ドル |

無料分で約1.5時間（CPUの375 vCPU分が先に尽きる）。超過の許容額2ドルで、さらに約5時間。SF10の取り込みと22本×5回の測定はこの範囲に収まる見込み。**ContainerからR2への読み込みが通信量（500 GBまで無料、超過0.04ドル/GB）に数えられるかは公式の文書から読めない**。06bの本番はカタログなし（外への通信なし）で測ったので、確かめていない。通信料は出る方に掛かると読み、06cの1回目の後に請求の画面で確かめる（`docs/ops/production-06c-tpch.md`）。SF10の22本×2を何度流しても、読み込みは数十GBで500 GBの内。

エンジンには、割り当ての2/3のメモリの上限を付け、超えた分はディスクへ退避させる（`apps/warehouse/src/engine-env.ts`、`crates/engine/src/runtime.rs`）。`standard-4` では上限 8 GiB、退避 12 GiB、並列度4。上限がないと、DataFusionは割り当てを超えて使い、Containerが落ちる（落ちても課金は稼働の時間だけ）。

## 4. ChatGPTの提案との違い

提案（Container Cost Guard、lite/basicのみ、同時1、アイドル30秒、連続5分、無料分の80%で停止、fail closed、Container内の独立した停止）の大筋は採る。次の点を変えた。

- 連続稼働5分と `lite`／`basic` のみでは、計画06cのSF10（`standard-4`）が完走しない。測定期間だけ許可を広げる方式にした。
- アイドル停止は30秒ではなく、段階0の判定条件の既定値60秒に合わせた。06bで待機の費用を測ってから見直す。
- Containersの通信量にも料金がかかる（日本などは500 GBを超えると0.04ドル/GB）。提案のシミュレーターは含めていない。
- 外部からのアクセスへの備え（Access、Rate Limiting、R2の非公開、再試行の上限、ログ）は提案に含まれていないので加えた。

## 5. やること

| いつ | 何を | 誰が |
|---|---|---|
| 今 | WorkersとDOのBlock usageを0.5ドルに下げ、通知メールを設定する。Budget alertsを2本作る | 開発者（ダッシュボード） |
| 今 | `apps/edge` に `preview_urls: false` と `limits.cpu_ms` を設定する | 済（このブランチ） |
| 最初のデプロイ前 | workers.devにAccessを有効にする。R2のバケットを非公開のまま作る | 開発者 |
| 計画06b | Budget DO、ウェアハウスDOのalarmによる停止、エンジンの `--max-lifetime`（済。`apps/warehouse`、[ローカルの記録](../measurements/06b-local-containers.md)）。ContainerからR2への通信が請求に数えられるかの確認（【本番】、未） | 実装 |
| 計画08 | Rate LimitingバインディングとAccessのトークン検証をHonoのミドルウェアにする。D1の問い合わせに索引を付ける | 実装 |
| 各計画の測定後 | リソースの削除と記録 | 開発者 |

## 出典（2026-11-30に参照）

- [Spend management（Billing）](https://developers.cloudflare.com/billing/manage/spend-management/)、[Workersのspend management](https://developers.cloudflare.com/workers/platform/spend-management/)、[Budget alerts](https://developers.cloudflare.com/billing/manage/budget-alerts/)
- [Containers Pricing](https://developers.cloudflare.com/containers/platform/pricing/)、[Containers Limits](https://developers.cloudflare.com/containers/platform/limits/)、[Scheduling policy](https://developers.cloudflare.com/containers/configuration/scheduling-policy/)
- [Workers Pricing](https://developers.cloudflare.com/workers/platform/pricing/)、[Workers Limits](https://developers.cloudflare.com/workers/platform/limits/)、[R2 Pricing](https://developers.cloudflare.com/r2/pricing/)、[Workers AI Pricing](https://developers.cloudflare.com/workers-ai/platform/pricing/)
- [workers.dev](https://developers.cloudflare.com/workers/configuration/routing/workers-dev/)、[Version URLs](https://developers.cloudflare.com/workers/versions-and-deployments/version-urls/)、[Rate Limiting binding](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/)
