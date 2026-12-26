# 3C-04 MCP の日時と結果上限の比較（ローカル）

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) 3C-04 のうち MCP の日時・結果上限比較 |
| 日時 | 2026-12-26 |
| 版 | HEAD `dd713b6` を基にした作業ツリー（未コミット変更あり） |
| 環境 | macOS、Node v26.13.0、pnpm 12.23.0、Apache Arrow 21.2.0、Vitest 5.1.2 |
| 範囲 | ローカルの単体試験のみ。本番、外部サービス、外部 IdP、ADBC/BI 実機は対象外 |

## 変更

- [`apps/edge/src/mcp/result.ts`](../../apps/edge/src/mcp/result.ts): Arrow の Timestamp を、既存 Web 表示（[`apps/web/src/client.ts`](../../apps/web/src/client.ts)）と同じ形式で秒以下の整数を保って返すようにした。TZ の UTC は `+0000`、LTZ は Arrow に付いたタイムゾーンの時点ごとの時差、NTZ は時差なしで表し、負 epoch・秒未満・NULL を保持する。DATE も Web と同じ `YYYY-MM-DD` にした。行・列・UTF-8 バイト上限の既存処理と、Decimal・64 ビット整数・NULL・重複列位置の扱いは維持した。
- [`apps/edge/test/mcp-temporal.test.ts`](../../apps/edge/test/mcp-temporal.test.ts): 実 Arrow IPC を `tableToIPC` で作り、`decodeResult` と `encodeMcpText` を通して、既存 Web 試験（[`apps/web/test/client.test.ts`](../../apps/web/test/client.test.ts)）と同じ期待値と照合する回帰試験を追加した。

## 実行結果

| コマンド | 終了コード | 結果 |
|---|---:|---|
| `rtk pnpm --dir apps/edge exec vitest run test/mcp-temporal.test.ts test/mcp-result-limits.test.ts test/result.test.ts` | 0 | 3 ファイル、30 試験合格（新規の日時・高精度数値・NULL と既存の結果上限試験） |
| `rtk pnpm --dir apps/edge exec vitest run test/mcp-temporal.test.ts test/mcp-result-limits.test.ts test/result.test.ts test/mcp.test.ts test/mcp-scope.test.ts test/mcp-deadline.test.ts` | 0 | 6 ファイル、71 試験合格 |
| `rtk pnpm --dir apps/edge run typecheck` | 0 | 型エラーなし |

## 確認した内容

- 実 Arrow の NTZ・UTC の TZ・時差付き LTZ で、負 epoch、マイクロ秒の秒以下、西暦 2400 年、NULL が Web 表示の期待値と一致した。
- 秒・ミリ秒の負 epoch と秒以下、複数バッチに分かれたアジア/コルカタのナノ秒（1970 年以前の負 epoch を含む）が一致した。
- DATE（DateDay / DateMillisecond）が Web と同じ `YYYY-MM-DD` になり、NULL を保持した。
- 安全な整数範囲を超える Int64（正負の境界を含む）と、負値・スケール付き・38 桁の Decimal が精度を落とさず文字列になり、NULL を保持した。Web の高精度値の表示と同じ十進表記である。
- 既存の `mcp-result-limits.test.ts` と `result.test.ts` を変更せず再実行し、行数・列数・UTF-8 バイト数の上限、切り詰め、精度・NULL・重複列の既存契約が合格した。

## 未済・制約

- Workers/Node の実サーバーと OAuth・MCP SDK を通す契約試験（`apps/edge/test/mcp-safeguards-contract.mjs` など）は実行していない。
- 他の担当と並行作業中のため、全ワークスペースの試験や他のアプリの試験は実行していない。
- ADBC・BI ツール・外部クライアントとの比較、本番環境、外部サービスはこの作業の対象外で未実施。

## 変更ファイル

- `apps/edge/src/mcp/result.ts`
- `apps/edge/test/mcp-temporal.test.ts`
- `docs/measurements/3c-mcp.md`
