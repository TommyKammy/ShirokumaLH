# restore-once

ローカル Native 復元を一度だけ実行するための補助ツール。Node.js 標準ライブラリだけを使い、`deploy/native/stack.mjs restore` の呼び出し以外の操作や Cloudflare 復元は行わない。対象は信頼されたホストの管理者が、誤って同じ承認を再実行しないようにする場面。同じ OS 利用者が消費印を削除することまでは防がない。

## 準備（管理者）

1. **新しい承認ディレクトリを 0700 で作る**。ディレクトリは承認ごとに新しくし、`tools/restore-once/run.mjs` を通常ファイルとしてその中へコピーする（シンボリックリンク経由の起動は拒否される）。実行時にリポジトリの他のファイルは変更しない。

   ```bash
   approval_dir="$HOME/restore-approval-001"
   install -d -m 700 "$approval_dir"
   install -m 600 tools/restore-once/run.mjs "$approval_dir/run.mjs"
   ```

2. **RC1 の `deploy/native/stack.mjs`、元インスタンス、未作成の復元先、アーカイブ、鍵、専用 Docker コンテキストを用意する**。すべて絶対パス。復元先はまだ存在してはならず、親ディレクトリは存在させる。元プロジェクトは事前に停止し、稼働中のコンテナを 0 にする。鍵はグループ・その他に権限を与えない（0600。既存の `stack.mjs` と同じく `0400` なども可）。アーカイブは通常ファイルで、`sha256` はそのバックアップの SHA-256。

3. **専用 Docker コンテキストを用意し、`approval.json` の `context` と同じ名前を有効にする**。専用コンテキストは `default` 以外の名前で、事前に Docker へ登録しておく。ツールは `docker context use` を実行せず、現在のコンテキストや Docker 設定ファイル、環境変数を書き換えない。`docker context show` が `context` と一致しない場合、`DOCKER_CONTEXT` が別名の場合、`DOCKER_HOST`・`DOCKER_TLS_VERIFY`・`DOCKER_CERT_PATH` が設定されている場合は実行を拒否する。有効化は管理者が事前に行う（例: `docker context use <名前>`、または実行環境で `DOCKER_CONTEXT=<名前>` を設定）。子プロセスの `stack.mjs` には元の環境を維持したまま渡し、`DOCKER_CONTEXT` だけを必ず承認済みの `context` に固定する。

4. **固定名 `approval.json` を 0600 で手作成する**。余分な項目や不足は拒否される。値は例であり、実パス・実ハッシュへ置き換える。秘密値は書かない。

   ```json
   {
     "stack": "/opt/shirokumalh/deploy/native/stack.mjs",
     "source": "/home/operator/lake",
     "target": "/home/operator/lake-restored-001",
     "archive": "/protected/backups/lake-001.gcm",
     "key": "/protected/keys/lake-001.key",
     "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
     "context": "restore-dedicated",
     "expiresAt": "2026-12-27T12:00:00.000Z"
   }
   ```

   ```bash
   chmod 600 "$approval_dir/approval.json"
   ```

   - `stack`, `source`, `target`, `archive`, `key`: 絶対パス。
   - `sha256`: アーカイブの SHA-256（16 進 64 桁）。
   - `context`: 専用 Docker コンテキスト名（`default` は不可）。
   - `expiresAt`: ISO 8601（タイムゾーン付き）。この時刻以降は実行しない。

## 実行

```bash
cd "$approval_dir"
node run.mjs
```

- 引数は受け付けない（引数付きや `run.mjs` 自身のシンボリックリンク経由は終了コード 64、消費しない）。固定名 `approval.json` だけを使う。
- **最初に**、同じディレクトリ内に `.restore-once-consumed/` を `mkdir` で排他的に作成し、ディレクトリを fsync する。これは `approval.json` の読み込みや Docker 確認より前に行う。消費印作成後のディレクトリ fsync または `attempt.json` 書込に失敗した場合は、失敗を握りつぶさず消費したまま終了コード **74** とし、復元を起動しない。
- 二度目、並行実行の敗者、期限切れ・設定エラー・復元失敗・再起動・クラッシュ後の再実行は終了コード **75**。消費ディレクトリと `attempt.json`／`result.json` は自動でも手動でも解除・削除する機能を持たない。作り直すと再実行できるため、再承認は**新しい承認ディレクトリ**で行う。
- 消費後、次をすべて確認してから、固定の Node 実行ファイル（`process.execPath`）で `node <stack> restore <target> <archive> <key>` だけを実行する。シェルは使わず、子プロセスの標準出力・標準エラーは破棄する（`ignore`）。
  1. 承認ディレクトリが 0700、`approval.json` が 0600 の通常ファイル
  2. `expiresAt` が有効かつ現在時刻より未来
  3. `stack` が通常ファイル、`source` に有効な `project` がある
  4. `target` が未作成で親ディレクトリが存在
  5. 鍵が通常ファイルでグループ・その他に権限がない
  6. アーカイブが通常ファイルで SHA-256 が `sha256` と一致
  7. Docker 環境に上書きがなく、有効なコンテキストが承認済みの専用コンテキストと一致
  8. SHA-256 確認後に元 Compose プロジェクト（`com.docker.compose.project=<source の project>`）の稼働コンテナが 0 であること、および期限がまだ未来であることを復元直前に再確認
- 復元コマンドが終了コード 0 の後、`target/project` が元と**異なる**有効なプロジェクト ID であり、`target/RESTORING` が**無い**ことを確認する。両方を満たし、`result.json` を記録できたときだけ標準出力へ `RESTORED_OFFLINE` を出して終了コード 0。結果記録に失敗した場合は終了コード **74** とし、`RESTORED_OFFLINE` を出さず要照合として扱う。復元後の起動（`stack.mjs up`）や照合はこのツールの範囲外。
- 復元先・元環境・`RESTORING`・消費印は失敗時に削除しない。

## 終了コード

| コード | 意味 |
|---:|---|
| 0 | 復元コマンド成功、別プロジェクト・RESTORING なしを確認 |
| 64 | 引数付き・シンボリックリンク経由など呼び出し違反（消費なし） |
| 65 | 承認・期限・パス・権限・鍵モード・SHA-256・Docker コンテキスト・元プロジェクト停止などの事前確認失敗 |
| 70 | `stack.mjs restore` の失敗、または復元後のプロジェクト／RESTORING 確認失敗 |
| 74 | 消費印の fsync／`attempt.json` 書込失敗（復元未起動）、または `result.json` 記録失敗（要照合） |
| 75 | 承認消費済み（二度目・並行実行の敗者・クラッシュ後） |

## 記録と秘密

- 消費ディレクトリ `.restore-once-consumed/`（0700）に `attempt.json` と `result.json`（0600）を書く。`result.json` は `status`、`reason`、開始・終了時刻、`restore` の試行有無・終了コード・`differentProject`・`restoringAbsent` だけを記録する。`result.json` を記録できない場合は終了コード 74 で、標準出力に `RESTORED_OFFLINE` を出さず、対象を手動で照合する。
- 鍵ファイルは `lstat` で種類とモードだけを確認し、**内容を読まない**。アーカイブは SHA-256 計算のため読むが内容を表示しない。承認のパス、鍵、秘密値、環境変数、`stack.mjs` や Docker の出力を結果や標準出力・標準エラーへ出さない。失敗時は理由コードだけを表示する。

## 試験

実 Docker、外部通信、実鍵を使わない。モックの `docker` と `stack.mjs`、一時ディレクトリだけで、成功、設定読込前の消費、失敗後、クラッシュ痕、期限切れ（SHA 後の再確認を含む）、事前確認失敗、並行実行、シンボリックリンク起動の拒否、fsync／`attempt.json`／`result.json` 書込失敗、子プロセスの両出力に流したダミー秘密の非表示、子環境の維持と `DOCKER_CONTEXT` 固定を確認する。

```bash
node --test tools/restore-once/run.test.mjs
```
