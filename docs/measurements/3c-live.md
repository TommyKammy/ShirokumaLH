# 3C ローカル統合試験ハーネス（3C-live）

| 項目 | 内容 |
|---|---|
| 計画 | 3C ローカル（3C ローカル統合試験ハーネス。`scripts/stage3c-live*`） |
| 日時 | 2026-12-26（初回の実エンジン実行は 10:51Z 前後。レビュー修正第2版・第3版後は単体試験のみ実施し、実エンジン再実行は利用者が行う） |
| 版 | ShirokumaLH `dd713b67f03c3b99fb9aafe02e8bcfc4f70d192c`（作業ツリーには並行担当の 3C 変更を含む）。Node v26.13.0、wrangler 4.168.0。初回フック確認は Python 3.13.11・`shirokumalh` 0.1.0・pyarrow 27.0.0 |
| 環境 | ローカル開発機（Apple Silicon macOS）。通常は固定のローカル開発用 Lakekeeper `http://localhost:8181` と SeaweedFS `http://localhost:8333`。`SHIROKUMA_3C_ISOLATED=1` では Lakekeeper `http://localhost:38181/catalog` と SeaweedFS `http://localhost:38333` に両方切り替える。専用ポートは共有実エンジン 18480、ネイティブエッジ（Node）8948、Wrangler dev ローカル 8949 |
| 条件 | 合成データと実行ごとの合成の秘密のみ。本番・外部サービス・実際の資格情報は使わない。一時ディレクトリ・プロセス・合成 DB／WH は終了時に掃除する |

## レビュー修正（第3版）

- **長いフックを非同期で待つ**: フック実行を `spawnSync` から非同期 `spawn` ＋完了待ち（`close` イベントの await）に変更した。実 Superset のような約 20 秒のフック中もイベントループを塞がないため、HTTP keepalive 接続の期限切れを避けられる。フックの終了（成功・失敗とも）を待ってから cleanup を実行し、フック失敗時も `finally` で cleanup を継続する。
- **cleanup の継続と書き込み非再送**: cleanup は `DROP DATABASE` と `DROP WAREHOUSE` を独立した手順として各 1 回だけ実行する。片方が `fetch failed` や非 200 で失敗しても残りのオブジェクトの削除を続行する。書き込み（DDL）は応答喪失前に確定している可能性があるため、自動再送は行わない。失敗内容は合成秘密を伏せて記録し、cleanup 失敗時は全体を失敗にする。
- **高精度 30 桁の直接リテラルは維持**: `12345678901234567890.1234567890` を数値リテラルとして直接挿入する指定は変更していない。
- **回帰試験**: フックが Promise を返して終了を待つこと、長時間フック中にタイマーが動く（イベントループを塞がない）こと、フック終了後に出力が揃っていること、cleanup が最初の書き込み失敗後も次のオブジェクトを 1 回だけ試して再送しないことを単体試験に追加した。単体試験は 10 件すべて成功（終了コード 0）。実エンジン試験は今回も実行していない。

## レビュー修正（第2版）

- **高精度 30 桁の数値リテラルを復元**: 型検証用の `DEC_VALUE NUMBER(38,10)` は、小さな値ではなく `12345678901234567890.1234567890` を数値リテラルとして直接挿入する。文字列を `CAST(... AS DECIMAL/NUMBER ...)` する経路は現時点で未サポート（501）のため使わない。両エッジの生 Arrow での精度問題はエンジン担当が修正中であり、ハーネスの期待値（`formatDecimal` で `12345678901234567890.1234567890` と完全一致すること）は緩めていない。
- **隔離ローカル試験スタック**: `SHIROKUMA_3C_ISOLATED=1` で、エンジン起動時に `SHIROKUMA_CATALOG_URI` を `http://localhost:38181/catalog`、`SHIROKUMA_S3_ENDPOINT` を `http://localhost:38333` に両方切り替える。0/1 以外の値はサービス起動前に終了コード 2 で拒否する。
- **フックの追加値**: 既存の `LH_URL`・`LH_TARGET`・`LH_PAT`・`LH_PAT2`・`LH_ADMIN_TOKEN`・`LH_TABLE`（`SHARED` の完全修飾名のまま）に加え、`LH_ROLE_A`・`LH_ROLE_B`（`LH_PAT`／`LH_PAT2` の発行対象ロール名）と `LH_USER_A_TOKEN`（ユーザー A の対話 SQL セッショントークン）を子環境で渡す。これらは端末・記録に出力しない。内部の実行秘密（`LH3C_*`・`SETUP_TOKEN`・`BETTER_AUTH_SECRET`）は引き続きフックへ渡さない。

## 対象と期待

`scripts/stage3c-live.sh` は新しい一時ディレクトリ（`umask 077`）で、共有の実エンジン（`crates/server`）、Node ネイティブエッジ、Wrangler dev ローカルの両環境を起動する。固定のローカル開発環境であることを `deploy/native/env.sh` のカタログ URI と S3 エンドポイントが localhost であることで確認し、`SHIROKUMA_3C_ISOLATED=1` では上記の固定ローカル試験専用スタックへ両方を切り替える。それぞれの環境に一意な合成名（`S3C_DB_*`・`S3C_WH_*`・`S3C_ROLE_*`・`S3C_USER_*`）を割り当て、次の正規の機能契約を両方で実試験する。

- **Better Auth 実メール認証と初期 admin**: 開発用 SQL セッションは無効（`POST /v1/sessions` の本文 `ADMIN` は拒否）。メール登録・サインインした本人を、初期管理者設定前は `SetupRequired` で拒否し、誤った `SETUP_TOKEN` は 403、正しい設定は 201（`recovered: false`）で `ACCOUNTADMIN` の SQL セッションを開く。
- **2 ロール・2 ユーザー**: 2 人のメール登録を `SHOW REGISTRATIONS` で確認し、`CREATE ROLE`・`CREATE USER ... FROM REGISTRATION`・`GRANT ROLE`・既定ロール／セカンダリなし・既定ウェアハウス／既定名前空間を設定する。両ユーザーの SQL セッションが期待するロール・既定ウェアハウスを継承することを確認する。
- **合成オブジェクト**: WH、スキーマ、共有表（`ID INT` 列を含む `LH_TABLE`）、行アクセスポリシーとマスキングポリシーを適用した表、型検証用表を作る。2 ロールで見える行（east／west）とマスク値が異なり、両方の既定 WH で共有表を `SELECT` できる。
- **監査 ID**: 対話セッションと PAT の各 SQL 応答の `x-shirokuma-query-id` を `SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY` の `QUERY_ID`・`EVENT_ID`（UUID）・`USER_NAME`・`ROLE_NAME`・`EXECUTION_STATUS = SUCCESS` と照合する。
- **型・長い結果**: `NUMBER(38,10)` に 30 桁の数値リテラル `12345678901234567890.1234567890` を直接挿入し、NULL、DATE、TIMESTAMP_TZ（UTC）、TIMESTAMP_LTZ（UTC とセッション `Asia/Tokyo` の両方）、VARIANT の 64 ビット超整数・Unicode・JSON null、1000 行×4096 文字の長い結果を、Arrow IPC の型・値・タイムゾーンメタデータと `TO_CHAR` 表示で照合する。対話セッションと PAT の両方で確認する。
- **PAT（2 個と一時 PAT）**: `POST /v1/pats`（対話 SQL セッション Bearer、`{role, expires_at, purpose:"read"}`）が 201 で `{token,id,...}` を返し、`DELETE /v1/pats/:id` が本人の対話セッションで成功する。未認証・期限欠落（400）・付与されていないロール・PAT での PAT 発行を拒否し、他ユーザーによる DELETE を拒否して PAT が生存することを確認する。固定ロールは `CURRENT_ROLE()`・`CURRENT_USER()` と行・マスクの結果で確認する。
- **権限変更・失効・期限切れ・保存結果拒否**: PAT 失効（DELETE）後、実時間 5 秒の期限切れ後、および `REVOKE SELECT` 後のそれぞれで、次の文・保存ページの GET・`RESULT_SCAN` が拒否されることを確認する。`REVOKE` 後は対話セッションの `RESULT_SCAN` も拒否され、`GRANT SELECT` で新しい `SELECT` が再び成功する。読み取り用途の PAT による書き込みは 403 で拒否される。
- **外部クライアント用フック**: `SHIROKUMA_3C_HOOK` が実行可能ファイルなら、通常照合の成功後かつ合成 DB の破棄前に、各環境で子環境 `LH_URL`・`LH_TARGET=native|workers`・`LH_PAT`・`LH_PAT2`・`LH_ADMIN_TOKEN`・`LH_TABLE`（共有表 `SHARED` の完全修飾名）・`LH_ROLE_A`・`LH_ROLE_B`・`LH_USER_A_TOKEN` を渡して呼ぶ。通常照合はフックの有無にかかわらず実行する。フックは非同期プロセスとして起動し終了を `await` で待ち、成功・失敗にかかわらず終了後に cleanup を行う。フックには実行の内部秘密（`LH3C_*`・`SETUP_TOKEN`・`BETTER_AUTH_SECRET`）を渡さない。
- **秘密の非表示と掃除**: 合成秘密（Better Auth 秘密、`SETUP_TOKEN`、パスワード、セッション／PAT トークン、`LH_USER_A_TOKEN` を含む）は標準出力・エラー・記録に出さない。失敗時のログ末尾も既知の秘密と Bearer を伏せる。終了時は一時ディレクトリと全プロセスを片付け、合成データベースとウェアハウスを各 1 回削除する。削除は片方の失敗で残りを省略せず、自動再送はしない。

## 実行方法

リポジトリのルートで、既存のローカル依存とビルド済み成果物を用いる。

```bash
rtk proxy bash scripts/stage3c-live.sh --prebuilt
SHIROKUMA_3C_ISOLATED=1 rtk proxy bash scripts/stage3c-live.sh --prebuilt
rtk proxy node --test scripts/stage3c-live.test.mjs
```

フックを使う場合は、外部クライアント担当が `LH_*` を読む実行可能コマンドを用意し、次で起動する。

```bash
PYTHONPATH=clients/python SHIROKUMA_3C_HOOK=/path/to/hook \
  rtk proxy bash scripts/stage3c-live.sh --prebuilt
```

`SHIROKUMA_3C_PREBUILT=1` でも `--prebuilt` と同じになる。ポートは `SHIROKUMA_3C_ENGINE_PORT`・`SHIROKUMA_3C_WORKERS_PORT`・`SHIROKUMA_3C_NATIVE_PORT` で変更できる。`--prebuilt` なしでは `apps/edge/scripts/build-core.sh`、`pnpm --filter @shirokumalh/edge build:node`、`cargo build -p shirokuma-server` を実行する。

## 観測結果

### 初回実エンジン実行（参考、レビュー修正前）

初回版は 2026-12-26T10:51Z 前後に `--prebuilt` で両ターゲットを実試験し、全フェーズとフック（Python クライアントの一時スモーク）が成功して終了コード 0 だった。このときの型検証用の値は `CAST(... AS DECIMAL(38,10))` で挿入しており、フックの子環境も今回追加した 3 値を含んでいなかった。初回実行後、専用ポートの待受プロセスなし、合成名前空間・S3 オブジェクトの残存 0 件を確認した。

### レビュー修正後（第3版）の単体試験（今回）

- `rtk proxy node --test scripts/stage3c-live.test.mjs`: **10 件すべて成功、終了コード 0**。
  - 長時間フック（0.3 秒の待機）が非同期に起動され、実行中もイベントループのタイマーが動くこと、フック終了後に出力ファイルが揃っていることを確認。
  - フック失敗・不正パスの拒否が Promise の reject として報告されること、フック成功時に追加の `LH_ROLE_A`・`LH_ROLE_B`・`LH_USER_A_TOKEN` が渡ることを確認。
  - cleanup で `DROP DATABASE` が `fetch failed` になった後も `DROP WAREHOUSE` を実行し、各書き込みが 1 回だけ（自動再送なし）呼ばれることを確認。
  - 既存の隔離モード、ヘルプ、子環境、30 桁 10 進整形の回帰試験も成功。
- `bash -n scripts/stage3c-live.sh`、`node --check scripts/stage3c-live.mjs`、`node --check scripts/stage3c-live.test.mjs` は成功。
- 今回は利用者の指示により実エンジン試験を実行していない。長時間フック後の cleanup と 30 桁数値リテラルの実照合は、実環境で利用者が確認する。

### レビュー修正後（第2版）の単体試験

- `rtk proxy node --test scripts/stage3c-live.test.mjs`: 8 件すべて成功、**終了コード 0**。
  - フックの子環境が `LH_ROLE_A`・`LH_ROLE_B`・`LH_USER_A_TOKEN` を含むこと、`LH_TABLE` が共有表名のままであること、内部の実行秘密を渡さないことを確認。
  - `--help` に `SHIROKUMA_3C_ISOLATED=1`、固定切替先 `localhost:38181/catalog`・`localhost:38333`、追加したフック環境名が表示されることを確認。
  - `SHIROKUMA_3C_ISOLATED=2` がサービス起動前に終了コード 2 で拒否されること、`SHIROKUMA_3C_HOOK` の不正パスが終了コード 1 で拒否されることを確認。
  - 高精度 10 進文字列整形の単体回帰試験は従来どおり 30 桁を保持する。
- `bash -n scripts/stage3c-live.sh`、`node --check scripts/stage3c-live.mjs`、`node --check scripts/stage3c-live.test.mjs` は成功。
- 利用者の指示により実エンジン試験を実行していない。

## 除外と理由

- 本番・Cloudflare 上・HTTPS の実測、性能値、BI ツールの実操作は 3C の本番限定／人による受入の項目であり、このローカルハーネスの対象外。
- レビュー修正後の実エンジン実行は、今回の指示（テストは単体のみ）により行っていない。エンジン担当の修正と隔離ローカル試験スタックを用いた通し試験は利用者が実施する。
- 通常ビルド経路（`--prebuilt` なし）は今回も未実行。構成は既存の `contracts.sh` と同じコマンドとしている。
- Python クライアントの単体試験一式（`clients/python/tests`）と ADBC／Flight SQL ドライバーの試験は外部クライアント担当の担当範囲。
- 合成データのみで、実データ・実資格情報・本番 URL は使っていない。

## 未済・保留

- 実エンジンでの通し試験（30 桁数値リテラル、両エッジの生 Arrow 精度修正後、`SHIROKUMA_3C_ISOLATED=1` の隔離スタック、約 20 秒の実 Superset フック後の cleanup、追加フック環境）は利用者が実施予定。
- ハーネスの単体回帰試験は第3版修正後 10 件すべて成功している。
- 外部クライアント担当の本格的な試験、BI ツール実操作、Flight SQL／ADBC の詳細照合、3C の本番限定・人による受入は別担当／別日程。

## 変更ファイル

- `scripts/stage3c-live.sh`
- `scripts/stage3c-live.mjs`
- `scripts/stage3c-live.test.mjs`
- `docs/measurements/3c-live.md`

既存の作業ツリーの差分（並行担当の 3C 実装を含む）は変更していない。
