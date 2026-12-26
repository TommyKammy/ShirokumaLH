# 3C キャンセル統合齟齬 修正記録（Edge 担当）

作業先: `cancel-work`（独立した一時コピー、Git なし）

## 対応内容

- `POST /v1/sql` の JSON に任意の `client_request_id`（小文字 UUIDv4）を受け付け、形式不正は 400 で拒否する。文ごとの照合補助IDであり、クエリIDや権限判定には使わない。
- 通常SQL（`runOnWarehouse` → `WarehouseGate.submit`）では、`client_request_id` をセッション鍵とともに内部封筒で門へ渡し、`WarehouseGate` の実行対象に保持した。公開応答・監査・`QUERY_TAG` には混ぜず、ユーザーの `QUERY_TAG` を上書きしない。
- `GET /v1/queries/active` の `queries[]` に、該当する通常SQLの `client_request_id` を付加する。クエリIDは従来どおりサーバー生成の独立UUIDを使う。
- 限定スコープ（`allowed` が admin+read ではない）は、認証済みセッション自身が発行した `client_request_id` 付き通常SQLだけを照会・中止の対象にする。
  - PAT（`sql:read`）とデバイスの `sql:read` は自セッションの対象のみ照会・中止できる。
  - 他セッション・他ユーザー・AI・照合補助IDなしの文・通常SQL以外は対象外（`OBJECT_NOT_FOUND`、中止しない）。
  - 書き込み専用など read のないスコープは従来どおり `INSUFFICIENT_PRIVILEGES`。
  - 通常ログイン（スコープなし）と admin+read は従来の可視範囲・AI を含む中止・`QUERY_TAG` 照合の互換性を維持。
- セッション鍵は応答・エラー・監査に開示しない（内部の門との照合にだけ使用）。
- Native 版（`node/runtime.ts`）では、門へ渡す内部封筒から実セッション鍵を取り出して `account.sessionInfo` と `probe` の照合に使い、`WarehouseGate.submit` へは元の封筒を維持して渡すよう修正した。これにより Native でも `client_request_id` 付き通常SQLが `Session does not exist` にならない。
- Native 固有の `activeQueries` は限定スコープの内部目印をそのまま門へ渡しており、門側で復号して自セッション限定にする既存契約と整合することを回帰試験で確認した（通常ログイン・PAT の active と `SYSTEM$CANCEL_QUERY`）。

## 変更ファイル

- `apps/edge/src/wire.ts`
  - 小文字 UUIDv4 判定、門向け内部封筒、限定スコープの内部照会目印。
- `apps/edge/src/warehouse/gate.ts`
  - `Run` に内部のセッション・`client_request_id`・通常SQL区分を保持。
  - `submit` で内部封筒を復号し、`activeQueries` で限定スコープを自セッションの対象だけに絞り、通常SQL応答へ `client_request_id` を付加（未指定なら省略）。
- `apps/edge/src/statement.ts`
  - `StatementOptions.clientRequestId`、通常SQLの門への伝達。
  - `queryControl` の限定スコープ判定・自セッション限定照会/中止・AI 非対象化・現行 admin+read/通常ログイン互換維持。
- `apps/edge/src/app.ts`
  - `POST /v1/sql` の `client_request_id` 検証と受け渡し。
  - `GET /v1/queries/active` で認証スコープを `queryControl` へ渡す。
- `apps/edge/src/node/runtime.ts`
  - Native の `warehouse` 入口で `decodeGateSubmitSession(session).session` を `sessionInfo`／`probe` の照合に使用。
  - `gate.submit` へは元の封筒を維持して渡し、門側で `client_request_id` を復号・保持する。
- `apps/edge/test/client-request-cancel.test.ts`（回帰試験）
- `docs/measurements/3c-cancel.md`（本記録）

## ローカル実行結果

### 回帰試験（要求コマンド）

```sh
rtk pnpm --dir apps/edge exec vitest run test/client-request-cancel.test.ts
```

- 結果: **PASS（4 tests passed / 1 test file passed）**
- 終了コード: **0**
- 試験内容:
  1. `client_request_id` の UUIDv4 小文字検証（不正形式は 400）、`QUERY_TAG` 非上書き、クエリIDと照合補助IDの非混同、通常ログインの従来照会・中止互換。
  2. PAT（`sql:read`）が自セッションの `client_request_id` 付き通常SQLだけを照会・中止し、他セッション・他ユーザー・AI・IDなし文を中止しないこと、応答にトークン/セッション鍵が含まれないこと。
  3. デバイス `sql:read` の同様の自セッション限定、`sql:write` の従来拒否（403 `INSUFFICIENT_PRIVILEGES`）、`sql:read sql:admin` の従来広範な中止互換、通常ログイン管理者の互換。
  4. Native 版（`createNodeEdge`、実エンジンは起動せずローカル偽エンジンで保留・中断のみ再現）で、`client_request_id` 付き通常SQLが `Session does not exist` にならず門へ届くこと、admin の active にIDが付くこと、PAT の限定スコープが自セッションの文だけを照会・中止し、他セッションの文を中止しないこと。

### 型検査

```sh
rtk pnpm --dir apps/edge exec tsc -p .
```

- 結果: **FAIL（既存の一時コピー欠落に起因するエラーのみ）**
- 終了コード: **2**
- 内容: この一時コピーに存在しない `scripts/stage3b-*.mjs`、`apps/warehouse/src/budget`・`controller` を参照する既存テストの TS2307 と、それに伴う既存テストの暗黙 any（TS7006）。今回変更したファイルのエラーは出力なし。

今回変更したファイルだけの型検査:

```sh
rtk pnpm --dir apps/edge exec tsc --ignoreConfig --noEmit --target ES2023 --module ESNext --moduleResolution Bundler --strict --noUncheckedIndexedAccess --exactOptionalPropertyTypes --isolatedModules --verbatimModuleSyntax --skipLibCheck --types @cloudflare/workers-types,node src/wasm.d.ts src/app.ts src/statement.ts src/wire.ts src/warehouse/gate.ts src/node/runtime.ts test/client-request-cancel.test.ts
```

- 結果: **PASS**
- 終了コード: **0**

## 未済・制約

- クライアント側（Python/ADBC 等）の照合・中止ロジックは別担当のため未変更・未検証。
- この一時コピーには `apps/edge/migrations`、`scripts`、`deploy`、`apps/warehouse` がないため、既存 Harness 利用テスト（`query-control.test.ts` 等）や全テストはローカル実行できていない。回帰試験はそれらに依存しない自己完結構成で追加した（Native 回帰試験も Better Auth のスキーマを一時生成し、実エンジンの代わりにローカル偽エンジンだけを使う）。
- 実機の Native 環境・実エンジンでの再確認は未実施（依頼どおりローカル修正と実エンジン起動不要の回帰試験のみ）。
- 本番・公開・外部サービス利用・コミットは未実施。既存差分は保全し、担当領域外は編集していない（`pnpm` が本一時コピーに生成した未追跡の `apps/edge/pnpm-lock.yaml` は後始末で削除）。
