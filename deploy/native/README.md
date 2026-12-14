# 単一ホスト版の導入と復元

[stack.yaml](stack.yaml) は配布用。開発用の `up.sh` と `compose.yaml` は固定資格情報を使うので配布先で使わない。Docker を操作できる人は保存した鍵も取得できる。管理者専用ホストで運用し、Docker のソケットをコンテナに渡さない。Lakekeeper の初期化は利用条件への同意を含むので事前に確認する。

## 初回

Linux x86_64、Docker Engine と Compose v2 以降（`up --wait` 対応）、Node.js 24、pnpm（ルートの packageManager 指定）、rustup、Zig と cargo-zigbuild を用意する。ビルド環境は [CI の container ジョブ](../../.github/workflows/ci.yml) に合わせる。Apple Silicon では x86_64 Linux 実行のサポートが要る。以降はリポジトリのルートから行う。

1. OIDC のクライアントに `https://lake.example.org/api/auth/callback/oidc` を登録する。発行者と最初の管理者の `sub` を IdP で確認する。ホストの HTTPS リバースプロキシからループバックの 8798 に転送し、外部公開は検証後に行う。
2. 暗号化したディスクに Docker から読める専用の親ディレクトリを用意する。インスタンスのディレクトリは未作成の名前を指定する。秘密クライアントの場合だけ、秘密管理機構から `OIDC_CLIENT_SECRET` を環境へ渡す。
3. 次を実行する。ビルドしたイメージは Git SHA とともに保持する。別ホストで使う場合は同じアーキテクチャに `docker save` と `docker load` で移し、イメージIDを照合する。

```bash
pnpm install --frozen-lockfile
export LH_IMAGE="shirokumalh-native:$(git rev-parse --short HEAD)"
deploy/native/build.sh "$LH_IMAGE"
export PUBLIC_URL=https://lake.example.org OIDC_ISSUER=https://login.example.org
export OIDC_CLIENT_ID=lake FIRST_ADMIN_SUBJECT=replace-with-verified-sub
instance="$HOME/lake"
node deploy/native/stack.mjs init "$instance"
node deploy/native/stack.mjs up "$instance"
node deploy/native/stack.mjs status "$instance"
curl -fsS http://127.0.0.1:8798/healthz
```

`init` でアカウント専用のプロジェクト名と乱数鍵を作る。`config.json` と生成される `s3.json` は秘密。インスタンスは 0700、ファイルは 0600 で管理し、Git やログに送らない。設定変更は停止中に行い、既存データの暗号鍵・DB 資格情報・発行者・管理者を上書きしない。`LH_PORT`、`MAX_RUNNING_INSTANCES`、`DAILY_RUN_SECONDS`、`STORAGE_LIMIT_BYTES` は初期化時に指定できる。既定値は順に 8798、4、86400、10737418240。SeaweedFS は起動時に専用ユーザーのみに読み取りを許可した設定をコンテナ内の tmpfs に作る。開発セッションと自由登録は無効。公開するポートはエッジだけ。DB、オブジェクト、監査用エンジンとカタログは内部ネットワークで使う。

## バックアップと更新

1. 入口・定期ジョブ・データ回収を止める。実行中の文を終え、`SHOW OPERATIONS` の未決着操作と対象、重要表の件数・代表値、権限、監査のクエリIDを控える。ウェアハウスを停止する。同じ Docker デーモンで別の管理作業を並行しない。
2. アーカイブと鍵の保管先に**別の保護された場所**を用意する。両方とも未使用のファイル名にする。暗号化した作業ディスクには非圧縮 tar 1個分の空きが要る。単一アーカイブは 64 GiB 未満（上限 2^36 − 32 バイト）。大きなデータはこの方式の対象外。
3. 次を実行し、終了コード0と `Backup sealed` を確認する。エッジを先に停止し、全サービス停止後に専用ボリューム3個を読み取る。正本・監査送信待ち・認証・結果のSQLite、PostgreSQL 17、SeaweedFS のデータと索引、Lakekeeper の暗号鍵を含む設定を1つにまとめ、毎回別の鍵で AES-256-GCM 暗号化する。元環境は停止したままになる。

```bash
archive=/mnt/protected/lake-001.gcm
key=/mnt/keys/lake-001.key
node deploy/native/stack.mjs backup "$instance" "$archive" "$key"
```

4. 更新先のコミットで新しいタグをビルドし、`LH_IMAGE` を切り替えて同じディレクトリに `up` する。既存の正本を保持したまま制御スキーマを版1に上げる。未知の版では起動を止める。更新前のバックアップの復元試験も行う。失敗時は入口を閉じたままにする。更新後のファイルを旧版で開かず、更新前の組を対応する復元対応版で別環境に戻す。更新後に書き込みを受けた場合は差分の照合が必要。

## 空の環境へ復元

同じ CPU・データ形式・依存バージョンのホストで配布イメージを用意する。`init` は実行しない。バックアップ取得後の元環境には書き込ませない。

```bash
restored="$HOME/lake-restored"
node deploy/native/stack.mjs restore "$restored" "$archive" "$key"
node deploy/native/stack.mjs up "$restored"
node deploy/native/stack.mjs status "$restored"
```

- `restore` は全体の認証が成功してから新しい専用ボリュームへ展開する。SQLite の整合性と正本の連番を確認し、セッション失効を正本に追記する。認証秘密を更新し、Web、OAuth、端末認可、署名鍵、認証用の一時情報、結果ページを破棄する。利用者・外部ID・権限・操作台帳は残す。サービスは次の `up` まで停止する。
- エラー終了したアーカイブは使用しない。復元中の `RESTORING` を消して起動せず、原因を解消して別の空の名前で再試行する。異常終了時の `.busy` と `.staging-*` は管理プロセスの停止を確認してから扱う。作業領域には平文の tar が残りうる。
- 入口を管理者だけに制限して再ログインし、事前に控えた表と行、読み取りと書き込み拒否、履歴を照合する。`SHOW OPERATIONS` と Iceberg の証跡を照らし、必要なら `ALTER OPERATION '<ID>' RECONCILE` を実行する。元の操作IDで再送する際は文と実行条件を変えない。未決着やカタログとの不一致があれば公開と回収を保留する。配布構成に自動回収ジョブは含めていない。外部の削除・期限切れ処理も照合後に再開する。

## 使い捨ての試験

`LH_IMAGE` を指定し `deploy/native/test.sh` を実行する。Docker から見えるリポジトリと空きポート 19879 が要る。任意で `LH_PREVIOUS_IMAGE` に同じコンテナ配置の旧イメージを指定できる。試験専用 IdP はコンテナ内のループバックで起動する。試験で払い出したプロジェクトだけを終了時に削除する。
