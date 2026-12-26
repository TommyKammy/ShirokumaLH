# 3C CLI の PAT 対応・CI 非対話実行・エラーと並行実行（レビュー修正版）

| 項目 | 内容 |
|---|---|
| 計画 | [段階3 の 3C-02 / 3C-04](../plans/stage-3.md)（ローカル範囲） |
| 判定 | **CLI のローカル回帰は合格（単体・疑似 API の別プロセス試験）。実エッジ結合は未実施** |
| 日時 | 2026-12-26 |
| 環境 | macOS、Node 26.13.0、pnpm 12.23.0、Vitest 5.1.2。ループバックの擬似 SQL API のみ使用 |
| 変更範囲 | `apps/cli` と `scripts/stage3c-cli*`、この記録。他担当の差分・計画・仕様・Git・環境ファイルは変更していない |
| 秘密 | PAT・対話 SQL セッション値は引数に出さず、環境変数または新規 0600 ファイルだけを使った。表示・エラー・試験出力・保存先への漏えいを回帰で検査した |

## 契約

- **PAT の利用**: 環境変数 `SHIROKUMA_PAT` に設定した PAT を、保存済みセッションより優先して SQL API の `Authorization: Bearer` に直接提示する。値は引数でも保存先でも受け取らない。空・空白・制御文字・過長は接続前に拒否する。
- **CI の非対話実行**: `SHIROKUMA_PAT` 利用時は CLI の SQLite 保存先を開かず、排他ロックも取らない。`-e`、`-f`、標準入力のバッチ実行が可能で、プロンプトを出さない。PAT の権限は読み取り専用なので、分類で書き込みと判定された文と `resume` は送信前に拒否する。`status` は PAT でも読み取りとして実行する。
- **PAT の発行・失効の認証**: `pat issue` / `pat revoke` は対話 SQL セッション専用の環境変数 `SHIROKUMA_SQL_SESSION_TOKEN` を明示したときだけ動作する。CLI の `login` が保存する `lhc.` トークンや、保存先のセッションは参照しない。通常の `login`（デバイス認証）トークンは API の `interactiveSqlAccess` が PAT 管理を受け付けない設計であり、CLI も未設定・`lhc.`・`lhp.` を要求送信前に拒否して、通常 `login` では発行できないことと取得手順を説明する。管理コマンドは保存先・ロックを開かず、値を保存・表示・ログ出力しない。
- **対話 SQL セッションの正規取得手順（API）**:
  1. Web のログイン（メール・パスワードまたは OIDC の Better Auth Cookie セッション）を確立する。CLI の `login` のデバイス認証トークンではない。
  2. Web ワークベンチと同じく、同じオリジンで Cookie と `Origin` ヘッダーを付けて `POST /v1/sessions` を呼ぶ。201 応答の `{token, session}` の `token` が対話 SQL セッションの Bearer トークン。
  3. PAT を管理する CLI の実行時だけ、そのトークンを `SHIROKUMA_SQL_SESSION_TOKEN` に設定する。値は保存先・引数・ログに残さない。
- **PAT の発行**: `pat issue --role ROLE (--expires-at UNIX_MS | --expires-in SECONDS) --out FILE`。期限と固定ロールを必須にし、`POST /v1/pats` へ `Authorization: Bearer <対話 SQL セッション>` と `{role, expires_at: Unix ミリ秒, purpose: "read"}` を送る。201 の `{token, id, ...}` を検証し、`--out` を `O_CREAT | O_EXCL | O_NOFOLLOW` 相当で新規作成して 0600 に設定し、JSON 全体を書く。既存ファイルは API を呼ばずに拒否し、失敗時は作成したファイルを残さない。標準エラーには ID だけを出し、PAT と対話 SQL セッションのトークンは出さない。
- **PAT の失効**: `pat revoke PAT_ID`。`SHIROKUMA_SQL_SESSION_TOKEN` の Bearer で `DELETE /v1/pats/:id` を呼ぶ。ID は安全な文字に限定して URL エンコードする。`SHIROKUMA_PAT` を設定していても管理操作には使わない。
- **エラーとログ**: 非 2xx はサーバー本文を表示せず、`コード (HTTP 状態)` と応答ヘッダーの `query_id` だけを標準エラーへ出す。PAT の 401 は `SESSION_EXPIRED SHIROKUMA_PAT が無効か期限切れです。`、対話セッションの 401 は従来の `SESSION_EXPIRED 再度 login を実行してください。`。ページ取得中に失効した場合も部分結果を返さず、同じ PAT を各ページの Bearer に使う。エラー本文にトークンが含まれていても CLI は表示しない。
- **既存経路の維持**: PAT なしの実 `login`（デバイス認証）/ `logout` / SQL / `status` / `resume` / 対話 PTY 経路は従来どおり保存先と SQLite の排他ロックを使う。対話中の Ctrl+C、複数文、ページング、操作 ID の既存試験は変更せず合格させた。
- **並行実行**: PAT 利用の複数プロセスは同じ接続先・同じ `SHIROKUMALH_HOME` でも保存先を作らず並行完了する。成否混在でも各プロセスの標準出力・終了コード・クエリ ID は独立し、秘密を漏らさない。

## 変更したファイル

- `apps/cli/src/options.ts` — `pat issue` / `pat revoke` の引数、期限・ロール・出力先・ID の検証、`SHIROKUMA_SQL_SESSION_TOKEN` と通常 `login` 不可のヘルプ。
- `apps/cli/src/pat.ts`（新規）— `SHIROKUMA_PAT` と `SHIROKUMA_SQL_SESSION_TOKEN` の検証、PAT 発行と新規 0600 出力、失効。管理コマンドから `State` 依存を除去。
- `apps/cli/src/client.ts` — Bearer 認証種別、PAT 直接提示、読み取り専用の書き込み拒否、失効メッセージ、エラー応答の安全な整形。
- `apps/cli/src/main.ts` — 管理コマンドは対話 SQL セッション環境変数のみで実行し、CLI 保存先を開かない。PAT 利用時に SQLite 保存先を開かない分岐、既存の対話・バッチ経路維持。
- `apps/cli/README.md` — PAT 発行・失効、`SHIROKUMA_PAT`、管理専用 `SHIROKUMA_SQL_SESSION_TOKEN`、通常 `login` の `lhc.` では管理できない理由、API の `POST /v1/sessions` 取得手順、CI 例、終了コード、並行実行、秘密の扱い。
- `apps/cli/test/options.test.ts` — PAT オプションの回帰。
- `apps/cli/test/pat.test.ts`（新規）— 環境値検証、管理専用環境変数、発行の要求/応答/0600/非上書き/失敗時の削除/非漏えい、通常 `login` トークン拒否、失効の回帰。CLI state の直接作成なし。
- `apps/cli/test/client.test.ts` — PAT の直接 Bearer、ページ取得、書き込み拒否、失効・エラーの非漏えいと部分結果拒否。
- `scripts/stage3c-cli.mjs`（新規、実行可能）— ローカル開発エッジ向けの CLI + Python 結合検証。ループバック限定。管理コマンドには `SHIROKUMA_SQL_SESSION_TOKEN` を渡し、CLI state を直接作らない。セットアップ SQL は HTTP API を直接使う。Python は `SHIROKUMA_TEST_PYTHON` または `--python` で指定し、固定パスを持たない。
- `scripts/stage3c-cli-hook.mjs`（新規、実行可能）— `scripts/stage3c-live.sh` の `SHIROKUMA_3C_HOOK` 用フック。`LH_URL` / `LH_TARGET` / `LH_PAT` / `LH_PAT2` / `LH_ADMIN_TOKEN` / `LH_TABLE` だけを受け取り、管理コマンドには `SHIROKUMA_SQL_SESSION_TOKEN` で API の対話セッションを渡す。CLI state は作らない。Python は環境指定可。
- `scripts/stage3c-cli.test.mjs`（新規）— ビルド済み CLI を毎回別プロセスで起動し、ループバックの擬似 API に対して実際の API 認証契約（`interactiveSqlAccess` は `lhc.` / `lhp.` を 403、通常の対話 SQL セッションだけ許可）を再現して検査する。実際の CLI `login` デバイスフローで保存先を作り、通常 `login` では PAT を管理できないことも検査する。CLI state への直接書き込みは行わない。
- `docs/measurements/3c-cli.md`（本書）。

## ローカル検証

すべてシェルに `rtk` を前置して実行した。外部サービス・本番・実 IdP・環境ファイルは使用していない。実行コードに `/tmp/lh3c...` の固定パスは含めず、ローカル実行時だけ環境変数で指定のテスト用 Python を渡した。

| 実行 | 終了コード | 結果 |
|---|---:|---|
| `rtk pnpm --dir apps/cli exec tsc -p .` | 0 | 型検査合格（出力なし） |
| `rtk pnpm --dir apps/cli test` | 0 | 6 ファイル・32 件合格、失敗 0（282 ms）。既存 23 件を維持し、PAT/オプション/クライアントの 9 件を追加 |
| `rtk pnpm --filter @shirokumalh/cli build` | 0 | `apps/cli/dist/cli.mjs` を生成（502.2kb） |
| `rtk env SHIROKUMA_TEST_PYTHON="$SHIROKUMA_TEST_PYTHON" node --test scripts/stage3c-cli.test.mjs` | 0 | 5 件合格、失敗 0（約 6.65 秒）。管理環境変数のみ許可・未設定/通常 login トークン拒否・API 403 契約・0600/非上書き/失効、CI 直接 Bearer・エラー・書き込み拒否・失効後拒否、10 プロセス並行（SQL 同時実行を観測、保存先未作成）、実 CLI `login`/`logout`/SQL 経路、`stage3c-live` フック経由の CLI と Python クライアントの擬似 API 照合 |
| `rtk node --check scripts/stage3c-cli.mjs && rtk node --check scripts/stage3c-cli.test.mjs && rtk node --check scripts/stage3c-cli-hook.mjs` | 0 | 構文検査合格（出力なし） |
| `rtk git diff --check -- apps/cli` と変更ファイルの行末空白検査 | 0 | 空白エラーなし（追跡済み差分・新規ファイルとも） |

`scripts/stage3c-cli.test.mjs` の擬似 API は、`POST /v1/pats` と `DELETE /v1/pats/:id` で通常の対話 SQL セッションだけを受け付け、`lhc.` の CLI login トークンと `lhp.` の PAT を 403 で拒否する。管理 CLI は未設定・通常 login トークン・PAT を要求前に拒否し、API の 403 本文に Bearer 値が含まれていても標準エラーへ出さない。発行ファイル・標準出力・標準エラー・操作レポートに PAT と対話 SQL セッション値が出ないことを検査した。実 CLI `login` は疑似デバイス認証 API で保存先を作り、SQL 実行は成功するが PAT 発行は説明付きで失敗することを確認した。テスト側からの保存先 SQLite への直接書き込みは行っていない。

フック試験では指定のテスト用 Python を環境変数で渡し、`clients/python` の `connect(url, token=...)`、`cursor.execute`、`fetch_arrow_table().to_pylist()`、`cursor.query_id`、失効後の拒否を CLI と同じ擬似 PAT API で実行し、CLI の JSON 結果と行が一致することを確認した。

## 未実施・要確認

- **実エッジ結合（未実施）**: ローカルの Lakekeeper / SeaweedFS / 実エンジンが起動しておらず、`deploy/native/env.sh` も参照しないため、実サーバーでの `scripts/stage3c-cli.mjs` / フック実行は行っていない。独自エッジ起動は不要との指示に従った。`scripts/stage3c-live.sh` 実行時に `SHIROKUMA_3C_HOOK=scripts/stage3c-cli-hook.mjs` で接続できる。実エッジでも管理コマンドは `LH_ADMIN_TOKEN`（実 API の Cookie 認証から得た対話 SQL セッション）を `SHIROKUMA_SQL_SESSION_TOKEN` に渡して実行する。
- **API からの正規取得手順は文書化のみ**: 実 IdP・ブラウザでの Web ログインから `POST /v1/sessions` を取得して `SHIROKUMA_SQL_SESSION_TOKEN` へ渡す実サーバー結合は未実行。手順は `apps/cli/README.md` に、Web ワークベンチと同じ Cookie セッションと `Origin` ヘッダーによる `POST /v1/sessions` の正規経路として記載した。
- **対象外**: 外部 SQL クライアント/BI 製品の比較、MCP の日時・結果上限比較、ADBC ドライバー配布と Flight SQL 照合、3C の総合判定。本記録は CLI と CI 用非対話実行のローカル回帰のみを対象とする。
