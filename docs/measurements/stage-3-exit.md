# 段階3　総合出口判定

2026-12-27 JST ｜ [正式計画](../plans/stage-3.md) ｜ [3D の技術判定と試験条件](stage-3d-exit.md)

**3A は正式受入済み。3B〜3D と追加是正版 `923511a50f24` はローカル成果を正式受入済み。段階3全体は保留、一般公開は不可。** 2026-12-27 JST の利用者決定により、本番観測・本番接続・SF10 性能測定・本番初回導入・役割別の受入は別途合意する。これらは公開前の必須条件として残し、今回の受入では配備・課金・公開を行わない。

| 範囲 | 確定したこと | 公開前に必要な判断・検証 |
|---|---|---|
| [段階2](stage-2-exit-rereview.md) | ローカルの定期実行と復旧を確認 | 本番の Cron → Workflows の継続運転は 3B-06 で判定。外部 AI は公開対象外 |
| [3A](stage-3a-exit.md) | 利用者が正式受入。管理者指摘2件は 3D で修正・再確認済み | 管理者による権限・監査の確認は役割別の受入で実施 |
| [3B](stage-3b-exit.md) | 利用者がローカル成果を正式受入 | 隔離先、残り枠と停止条件、別の復元運用者、撤去を合意してから本番観測 |
| [3C](stage-3c-exit.md) | 利用者がローカル成果を正式受入 | 本番接続、SF10 測定は別途合意。分析者本人が両環境で集計・更新 |
| [3D](stage-3d-exit.md) | 利用者が Loopo 版モックを正式受入。2026-12-27 JST に技術判定に合格し、利用者が製品のローカル成果を正式受入 | 公開候補からの本番初回導入、復元・撤去、役割別の受入が残る |
| [追加是正 IR-01〜05](stage-3-ir-exit.md) | 2026-12-27 JST に5件と回帰で検出した2件のローカル技術判定に合格。同日、利用者が是正版 `923511a50f24` のローカル成果を正式受入 | 受入時点はローカル検証のみ。後続の CI は下表に記録。本番検証は別途合意 |

## main への統合と Codex 指摘9件の是正

**統合・是正は完了。** 先行する独立レビュー IR-01〜05 とその回帰2件は下記9件の集計に含めない。チェック数は各 PR の最終コミットで確認した。

| PR | マージ時刻（2026-12-27 JST） | 検証した先頭コミット → main | GitHub Actions | 内容 |
|---|---|---|---|---|
| [#130](https://github.com/TommyKammy/ShirokumaLH/pull/130) | 07:18 | `4d0bed3790` → `12dceb9` | 14/14 成功 | 3A〜3D・追加是正 IR-01〜05 と回帰対応を統合 |
| [#131](https://github.com/TommyKammy/ShirokumaLH/pull/131) | 07:55 | `cca6a026f6` → `670fea2` | 14/14 成功 | PR #130 の後半4件を是正 |
| [#134](https://github.com/TommyKammy/ShirokumaLH/pull/134) | 09:16 | `4dee2c907f` → `1dbd748` | 14/14 成功 | PR #130 の前半4件と PR #134 の追加1件を是正 |

| 指摘元 | 修正 PR | 是正内容と確認結果 |
|---|---|---|
| [#130・9c0bbe413a・1](https://github.com/TommyKammy/ShirokumaLH/pull/130#discussion_r5062998922) | #134 | BI の文字列でバックスラッシュと引用符をエスケープ。Windows パスで確認 |
| [#130・9c0bbe413a・2](https://github.com/TommyKammy/ShirokumaLH/pull/130#discussion_r5062998925) | #134 | 空の executemany は SQL 送信0件、行数0。空リストと空イテレーターで前の結果も消去 |
| [#130・9c0bbe413a・3](https://github.com/TommyKammy/ShirokumaLH/pull/130#discussion_r5062998928) | #134 | IFF・DECODE の Decimal は最大整数桁と最大小数桁を合算。38桁を超える場合は丸めずにエラー |
| [#130・9c0bbe413a・4](https://github.com/TommyKammy/ShirokumaLH/pull/130#discussion_r5062998931) | #134 | 接続先オリジンとパス接頭辞を分離。実 Python クライアントとローカル HTTP で認証・SQL・後続ページを確認 |
| [#130・4d0bed3790・5](https://github.com/TommyKammy/ShirokumaLH/pull/130#discussion_r5063029789) | #131 | BI のドル引用内の `?` を保持し、引用外だけをバインド |
| [#130・4d0bed3790・6](https://github.com/TommyKammy/ShirokumaLH/pull/130#discussion_r5063029792) | #131 | ADBC の CurrentCatalog・CurrentSchema の取得と設定は未対応を返す。完全修飾名を使用 |
| [#130・4d0bed3790・7](https://github.com/TommyKammy/ShirokumaLH/pull/130#discussion_r5063029797) | #131 | ADBC で先頭・後続ページの Arrow IPC 終端欠損を拒否 |
| [#130・4d0bed3790・8](https://github.com/TommyKammy/ShirokumaLH/pull/130#discussion_r5063029801) | #131 | ADBC の照会・再試行・取消要求で2秒の期限を共有。応答停止時はサーバー側の取消未確認を通知 |
| [#134・da1259e・9](https://github.com/TommyKammy/ShirokumaLH/pull/134#discussion_r5063513791) | #134 | 整数と Decimal の混在時は元の分岐から必要桁数を計算。DECODE の分岐順を変えても同じ値と精度になることを確認 |

ローカル回帰は #131 で BI 10件・ADBC 39件、#134 初版で BI 13件・Python 75件・エンジン185件が成功。#134 追加修正後はエンジン187件が成功した。再実行分は合算しない。

## 再判定の順序

1. 統合後のソース基準は `1dbd748`。3D 受入版 `8502680d4eec` と追加是正の受入版 `923511a50f24` の[既存証跡](stage-3-ir-local/archives.sha256)は当時の配布物に限定する。次の候補を同一ソースから再生成し、版・ハッシュを確定して変更の影響を受ける試験を再実行する。
2. 別途合意を得た範囲で、3B・3C と段階2自動化の不足分を同じ候補で確認する。費用上限、停止基準、担当者を実行前に記録する。
3. 既存アカウントの空の隔離先で配布経路、初回 OIDC、監査反映、実接続、復元と撤去を検証する。初回と再試行を分ける。新規 Cloudflare アカウントは対象外。
4. 初見の運用者が資料だけで導入・復元・撤去し、管理者が権限と監査、データエンジニアが差分投入と再処理、分析者が集計と更新を行う。各人の版、所要時間、詰まった手順、結果、受入判断を記録する。
5. 未解決の重大な正確性・権限・復旧・費用制御の問題がなく、必須条件がすべて合格した時点で再判定する。実際の公開は別の操作とする。
