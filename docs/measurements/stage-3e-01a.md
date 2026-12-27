# 3E-01A　Cloudflare 読取専用事前調査

2026-12-27 JST ｜ [計画](../plans/stage-3e.md) ｜ [開始前の合意票](stage-3e-00.md) ｜ [観測手順](../ops/stage3b-observation.md)

**2026-12-27 JST に利用者が 3E-01A の読取専用調査結果を正式に受け入れた。3E-01B の本番観測・課金は別途合意まで保留。** 調査時点の残量は予約されていない。以下の試算、実施日時、停止条件は提案段階にあり、今回の受入に実行許可は含まれない。

RC1 は `7c18b3e` 固定。管理 API・管理画面と公開資料を参照。配備、トークン発行、設定変更、データ投入、Worker 呼出し、停止操作、課金を伴う試験は実施していない。

## 確認できたこと

- 既存の計測設定にある Workers サブドメインと接続先の管理情報が一致。対象識別子・既存資源名・非公開 URL・請求原票は掲載しない。
- Cloudflare MCP の GET で Worker scripts、DO 名前空間、D1、R2、Container applications、Workflows、Pipelines の pipeline・stream・sink の計9分類を確認。返却された一覧で候補接頭辞 `shirokumalh-3e01-` の一致は0件。確保や作成権限の実証はしていない。配備前に再確認する。
- Containers の live usage は稼働0台、vCPU・メモリ・ディスク使用量0。アカウントの Workers 既定使用モデルは standard。いずれも月間残枠や現契約の証明には使わない。
- MCP の subscriptions と billing/usage は権限不足。利用者のサインイン後に同じ対象の管理画面で契約、支払い請求可能な使用量、予算アラート、支出上限を参照した。Workers Paid・R2 Paid の継続を確認。表示25項目の従量部分は合計 USD 0.00。基本料金・税等を含む確定請求額や期末予測ではない。
- Workers・Durable Objects（DO）には製品別のアカウント共通ハード上限がある。支出上限の画面は最終更新5日前。既存の予算アラートはいずれも今回の費用目標より高く、停止手段には使えない。共有設定は維持する。請求期間、個別上限、アラート額、使用量・残り枠の概算は Git 管理外の非公開記録 `target/stage3b-observe/3e01a/baseline.json` に保存。K 表示の丸めと集計遅延がある。
- [Workers](https://developers.cloudflare.com/workers/platform/spend-management/) の新規呼出しや [DO](https://developers.cloudflare.com/durable-objects/platform/spend-management/) の要求・アラームは上限適用で影響を受ける。専用の名前空間だけでは他用途への影響を防げない。独立停止経路は同一アカウントの Worker・DO が使えない場合も想定する。
- 余裕が比較的小さいのは DO のリクエスト数。観測で使える量は共有残量の一部とする。Lite 3,600秒の資源量は CPU 最大225 vCPU秒、メモリ900 GiB秒、ディスク7,200 GB秒。各々調査時の表示残量内。CPU・メモリ・ディスクの範囲に限り、他用途の増分がなければこの仮定で追加従量料金は発生しない。Pipelines の JSON 出力枠は独立した表示を確認できず、Parquet/Iceberg の値を流用しない。

## 24時間の試算と制御案（未合意）

含有枠を差し引かず、CPU を全量使用とした感度試算。Lite の vCPU 1/16、メモリ 0.25 GiB、ディスク 2 GB で、集計稼働 3,600 秒なら
`3600 × (0.0625 × 0.000020 + 0.25 × 0.0000025 + 2 × 0.00000007) = USD 0.007254`。
同じ仮定で standard-1 は USD 0.074016、standard-4 は USD 0.40104。管理・復元を含め複数サイズを使えば個別の秒数で積み上げる。[仕様](https://developers.cloudflare.com/containers/platform-details/limits/)・[料金](https://developers.cloudflare.com/containers/pricing/)・[RC1 の費用計算](../../apps/warehouse/src/budget.ts)を参照。

[Pipelines](https://developers.cloudflare.com/changelog/post/2026-08-03-pipelines-billing-enabled/) のステートレス SQL 変換と JSON 出力を各1 GB と仮定すると USD 0.07。R2 の操作・保存、通信、Workers、DO、D1、Workflows、監査等は別計算。いずれも部分試算であり、全体費用・請求上限の保証はない。

初回は JST 08:30〜翌08:30、9時台と23時台を含め、自動延長なし。合成データ、AI 無効、同時1台・待機0台、保存1 GiB、日付境界をまたぐ観測全体で管理・復元を含め累積3,600秒を暫定案とする。通常5分、高負荷時1分ごとに台帳を照合し、全体の追加 USD 1 で再予測、1.50 で高負荷処理保留、2 到達見込みで停止、目標3未満。以下の個別条件が先なら金額にかかわらず止める。

- Workers・DO 各指標について、開始時の表示残量から他用途の見込みと停止・撤去の予備を控除。観測割当はその10%以内を初回案とし、80%で新規負荷を保留、到達見込みで投入・定期処理を停止する。観測元・復元先の合算で管理する。各製品の超過課金見込み、計測不能、既存サービスへの影響も停止条件。観測量と必須測定が両立しない場合は開始を保留する。
- [RC1 の monthStart](../../apps/warehouse/src/budget.ts) は UTC 月初で近似する。管理画面の Workers・DO の期間とは区切りが異なる。Containers の請求起算日は別途照合し、製品間で同一と仮定しない。初回は契約更新後の残量再確認を経て、UTC 月初と請求更新をまたがない窓を優先する。実行別の累積台帳は期間変更や再起動でもリセットしない。

## B の開始前に残る判断

1. 開始直前に対象の契約・請求期間とサービス別残量を再照合し、他用途・再試行・撤去分を見込み、測定量、金額、秒数、停止基準と日時を確定する。請求反映が遅い場合の即時見積もりを準備する。
2. 観測元と復元先の専用資源を別々に列挙。Antigravity（Gemini 4 Neon、Effort Medium）には復元先に限定した実行経路を用意し、元環境変更不可・一回限り・再承認を確認する。Native の実績だけで Cloudflare への権限付与は行わない。
3. 独立停止担当、費用・撤去確認者と連絡手段を指定。主担当のセッション終了時も監視・停止可能なことを確認。追跡不能、隔離逸脱、予算超過見込み、予定外起動・重複時は投入と定期処理を止め、[Budget 停止](../../apps/warehouse/src/index.ts)とアプリ外からの停止、稼働・リース0を確認する。自動再開しない。
4. 作成台帳を基に両環境の定期処理・Workflow、Pipelines の3分類、Worker・DO、Container、D1、R2、監査先、専用認証情報を照合して撤去・失効する。残存0と請求見込み・確定額を記録する。既存共有資源は対象外。
5. 利用者による B の開始・課金の明示合意を得る。A の調査承認は B に引き継がない。
