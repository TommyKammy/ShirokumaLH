# restore-workers-once

Cloudflare Workers 復元委任を**ローカル限定**で予行するための一度限り実行ツール。Node.js 標準ライブラリだけを使い、既存のローカル統合 fixture `scripts/stage3b-restore-verify.mjs --only workers` を固定コマンドで起動する。このツール自体とモック試験は Cloudflare API・本番環境・外部通信・課金・実 Docker を使わないが、**実 fixture の実行はローカル隔離 Docker スタック（Lakekeeper `localhost:28181`・SeaweedFS `localhost:28333` 等）とビルド済みローカル成果物を前提とする**。本番 Docker・Cloudflare には接続せず、Cloudflare 上の復元は行わない。**本番の復元許可や本番実行の代わりにはならない。**

## 分担と境界

- **オペレータは要求のみ**を行う。実際に委任する `./request` は、ホストが事前に照合した `jobId`・元・先に対応する専用窓口に対する**引数なし要求のみ**。ツールは別の要求パラメータを受け取らず、`jobId`・元・先の対応付けと事前照合はホスト側で行う。オペレータは承認ファイルの作成、引数の追加、任意コマンドの実行、ホストの起動は行わない。
- **管理者**が、ホスト側で事前照合済みの要求内容に対応する新しい承認ディレクトリ（0700）と `approval.json`（0600）を発行し、信頼済み RC 展開先を用意する。
- **ホスト**が承認ディレクトリ内へコピーされた `run.mjs` を引数なしで起動する。ツールが起動できるのは、承認された `rcRoot` 直下の固定パス `scripts/stage3b-restore-verify.mjs` に `--only workers` を付けた固定形だけ。シェルは使わず、承認の論理名や job id をコマンド引数へ渡さない。
- **ローカル環境だけ**を許可する。`environment` は `"local"`、`scope` は `"local-workers-fixture"` に固定し、子プロセスへ渡す環境変数は `HOME`・`PATH`・`TMPDIR`・`TMP`・`TEMP` の明示許可だけに限る。`HOME` はホスト管理のローカルキャッシュ（`scripts/stage3b-catalog.mjs` の `stageEnv()` が使うローカル `uv --offline fastavro==1.14.0` キャッシュ等）のために渡す。本番向け認証情報（`CLOUDFLARE_*`、`CF_*`）、`NODE_OPTIONS` などその他の変数は継承しない。

### 承認上の論理名と実際の fixture 環境の違い

`source` と `destination` は承認上の**固定された論理名**であり、互いに異なることを確認するだけで、実在する Cloudflare リソースやパスには対応しない。実際の `scripts/stage3b-restore-verify.mjs --only workers` は、隔離されたローカル Lakekeeper／SeaweedFS 上に毎回ランダムな専用 warehouse・bucket（`lh3b-workers-source-<salt>` など）を作り、一時ディレクトリを終了時に削除する。承認の論理名はその実名でも識別子でもない。したがってこのツールの成功は、ローカル統合 fixture の Workers 経路が合格したことだけを示し、Cloudflare 本番への復元可否・権限分離・本番データの一致を証明しない。

## 準備（管理者）

1. **新しい承認ディレクトリを 0700 で作る**。承認ごとに新しくし、`tools/restore-workers-once/run.mjs` を通常ファイルとしてその中へコピーする（シンボリックリンク経由の起動は拒否される）。

   ```bash
   approval_dir="$HOME/workers-restore-approval-001"
   install -d -m 700 "$approval_dir"
   install -m 600 tools/restore-workers-once/run.mjs "$approval_dir/run.mjs"
   ```

2. **信頼済み RC 展開先 `rcRoot` を用意する**。絶対パスで、`rcRoot/scripts/stage3b-restore-verify.mjs` が通常ファイル（シンボリックリンク不可）であり、SHA-256 がツールに固定された次の値と一致すること。

   ```text
   caad6fbc2715f7aa8ae80d7dab34936491367bc78793363fe5bc57f801f7b731
   ```

   ```bash
   shasum -a 256 "$rc_root/scripts/stage3b-restore-verify.mjs"
   ```

   実 fixture を実行するには、既存のローカル隔離 Docker スタック（Lakekeeper `localhost:28181`、SeaweedFS `localhost:28333`）、ローカル依存とビルド済みバイナリ、使い捨てのローカルデータを別途整える。スクリプトは固定のローカル fixture であり、本番 Docker や Cloudflare へ接続しない。

3. **固定名 `approval.json` を 0600 で手作成する**。余分な項目や不足は拒否される。秘密値は書かない。`jobId`・`source`・`destination` はホストが事前に照合した対応関係を記録するもので、ツールは `approval.json` 以外の要求パラメータを読み取らない。`source` と `destination` は小文字の論理名で、同一にしてはならない。

   ```json
   {
     "jobId": "3e01b-workers-001",
     "source": "workers-source",
     "destination": "workers-restore",
     "scope": "local-workers-fixture",
     "environment": "local",
     "rcRoot": "/opt/shirokumalh/rc1",
     "expiresAt": "2026-12-27T12:00:00.000Z"
   }
   ```

   ```bash
   chmod 600 "$approval_dir/approval.json"
   ```

   - `jobId`: 英数字で始まる 1〜128 文字（英数字・`.`・`_`・`-`）。
   - `source` / `destination`: 小文字英数字と `-` の論理名（3〜63 文字）、異なる値。
   - `scope`: `local-workers-fixture` のみ。
   - `environment`: `local` のみ。
   - `rcRoot`: 信頼済み RC 展開先の絶対パス。
   - `expiresAt`: ISO 8601（タイムゾーン付き）。実在する暦日時のみ許可し、`2027-02-29` や `24:00:00` などは拒否する。この時刻以降は実行しない。

## 実行（ホスト）

```bash
cd "$approval_dir"
node run.mjs
```

- 引数は受け付けない（引数付きや `run.mjs` 自身のシンボリックリンク経由は終了コード 64、消費しない）。固定名 `approval.json` だけを使い、別の要求パラメータは受け取らない。`./request` の実装や要求受付はこのツールに含まれず、ホストが専用窓口で引数なし要求を受け、事前照合した `jobId`・元・先に対応する承認だけをこのツールへ渡す。
- **最初に**同じディレクトリ内に `.restore-workers-once-consumed/` を `mkdir` で排他的に作成し、ディレクトリを fsync する。これは `approval.json` の読み込みや検証スクリプトの確認より前に行う。消費印作成後のディレクトリ fsync または `attempt.json` 書込に失敗した場合は、失敗を握りつぶさず消費したまま終了コード **74** とし、検証を起動しない。
- 二度目、並行実行の敗者、期限切れ・設定エラー・検証失敗・再起動・クラッシュ後の再実行は終了コード **75**。消費ディレクトリと `attempt.json`／`result.json` は自動でも手動でも解除・削除する機能を持たない。再実行には新しい承認ディレクトリと新しい承認が必要。
- 消費後、次をすべて確認してから起動する。
  1. 承認ディレクトリが 0700 の通常ディレクトリ、`approval.json` が 0600 の通常ファイルで、項目が過不足なく有効
  2. `expiresAt` が有効かつ現在時刻より未来（SHA-256 確認後、起動直前にも再確認）
  3. `jobId`、異なる `source`／`destination`、許可範囲 `local-workers-fixture`、環境 `local` がすべて承認と一致
  4. `rcRoot`、`rcRoot/scripts`、`scripts/stage3b-restore-verify.mjs` がシンボリックリンクでない所定の種類で、スクリプトの SHA-256 が固定値と一致
- 起動は固定の Node 実行ファイル（`process.execPath`）で `node <rcRoot>/scripts/stage3b-restore-verify.mjs --only workers` のみ。シェル不使用、標準出力・標準エラーは `pipe` で捕獲する（`ignore` にしない）。検証器は専用の POSIX プロセスグループで起動する。Windows は非対応。標準出力と標準エラーの合計上限は16 MiB。30分の期限超過、出力超過、中断（SIGINT・SIGTERM・SIGHUP）では同じグループに `SIGKILL` を送り、親の終了とグループの消滅を確認する。失敗理由は `verify_timeout`、`verify_output_limit`、`verify_interrupted`（終了コード70）。
- 検証器の `TMPDIR`・`TMP`・`TEMP` は専用の一時ディレクトリに統一し、正常・異常終了時に削除する。検証器だけが終了して子孫が残った場合も停止し、正常な報告があっても成功にしない。残存や削除失敗は `verify_cleanup_failed`（70）。別グループへ離脱したプロセス、管理ツール自体の強制終了、外部の永続データはこの処理の対象外。異常時は残存を照合し、同じ承認で再実行しない。
- 子出力は解析のためだけに使い、生の標準出力・標準エラーは画面にも結果にも書かない。最終 JSON 報告から件数と成否だけを取り出し、次をすべて満たした場合だけ成功とする。
  - 子プロセスが終了コード 0（シグナルなし）
  - 報告の `target` が `["workers"]` だけ
  - `requiredPassed === requiredTotal` かつ `requiredTotal >= 92`
  - `failures` が空かつ `gaps` が空
- 成功時は `result.json` を記録して標準出力へ `WORKERS_RESTORE_REHEARSAL_OK` を出す。`result.json` の記録に失敗した場合は終了コード **74** とし、成功表示を出さず手動照合とする。

## 終了コード

| コード | 意味 |
|---:|---|
| 0 | 固定のローカル Workers fixture が条件（92 件以上、全必須合格、失敗・gap なし）を満たした |
| 64 | 引数付き・シンボリックリンク経由など呼び出し違反（消費なし） |
| 65 | 承認・期限・job id・論理名・許可範囲・環境・rcRoot・スクリプト種別・固定 SHA-256 の事前確認失敗 |
| 70 | 検証スクリプトの起動失敗・タイムアウト・失敗終了・報告不正・対象違い・件数不足・failures/gaps 残存 |
| 74 | 消費印の fsync／`attempt.json` 書込失敗（未起動）、または `result.json` 記録失敗（要確認） |
| 75 | 承認消費済み（二度目・並行実行の敗者・クラッシュ／再起動後） |

## 記録と秘密

- 消費ディレクトリ `.restore-workers-once-consumed/`（0700）に `attempt.json` と `result.json`（0600）を書く。
- `result.json` が記録するのは、`status`、`reason`、開始・終了時刻、および `verify` の `attempted`・`exitCode`・`requiredPassed`・`requiredTotal`・`failureCount`・`gapCount`・`passed` だけ。子出力の本文、チェック名・詳細、承認のパス・論理名・job id、秘密値は記録しない。
- 子プロセスの両出力に含まれる秘密や詳細は画面にも結果にも出さず、失敗時は理由コードだけを表示する。

## 試験

モック試験は実 Cloudflare、実 Docker、外部通信、実資格情報を使わない（実 fixture 自体の前提は前記のローカル隔離 Docker スタック）。モック起動、一時ディレクトリ、実スクリプトのコピー（SHA 一致確認用）だけで、正常、子出力の秘密非表示と件数のみ記録、ローカル環境以外の拒否と子環境の明示許可制御、タイムアウト失敗、失敗、期限切れ（SHA 後再確認を含む）、対象違い、事前確認失敗、クラッシュ痕、並行実行、再実行 75、書込失敗、シンボリックリンク起動の拒否を確認する。

```bash
node --test tools/restore-workers-once/run.test.mjs
```

同じ OS 利用者による消費印の削除や、ツールを経由しない操作は防がない。別担当による復元・本番権限分離・Cloudflare 本番復元はこのツールの範囲外。
