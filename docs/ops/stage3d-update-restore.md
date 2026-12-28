# 3D-02 更新・復旧・書込み再開後照合・安全な撤去

| 項目 | 内容 |
|---|---|
| 対象 | 段階3D-02 の運用ガイド。Cloudflare とネイティブの更新、空環境への復旧、書込み再開後の差分照合、専用資源の撤去 |
| 状態 | ローカル文書と回帰試験。**本番リリース・一般公開は未公開**。今回のローカル検証では実環境操作を行っていない。3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照（配布物に同梱しない） |
| 前提 | [ADR-0001](../adr/0001-platform-and-dependencies.md) の標準経路を維持する。実データ・秘密・実在アカウント ID を文書やログへ書かない |
| 関連 | [配布物と検証](stage3d-package.md)、[導入ガイド](stage3d-onboarding.md)、[Cloudflare 配布手順](../../deploy/cloudflare/README.md)、[単一ホスト版](../../deploy/native/README.md)、[元環境を保持する Cloudflare 復元](cloudflare-restore.md)、[1A-11 本番判定手順](production-1a-11.md) |

<a id="update"></a>

## 更新

版固定のローカル配布物を作り、検証してから使う。本番リリースや公開操作は含めない。

```bash
out="$(mktemp -d /tmp/shirokumalh-stage3d.XXXXXX)"
node scripts/stage3d-package.mjs build --env all --out "$out"
node scripts/stage3d-package.mjs verify --dir "$out"
```

1. **版と証跡を固定する**。現在の版・コミット・ロックファイル・Compose イメージ・主要設定の識別子（秘密を除く）を記録する。新しい版の配布物をビルドして未検証のまま使わず、`verify --dir` で許可リスト・SHA-256・Apache-2.0・必須ファイル・固定イメージ・標準経路のメタデータを確認する。
2. **書き込みを止める**。入口の一般利用を閉じ、Task・Pipe・GC・Cron/Workflow の新規実行を止める。実行中の文を終え、Warehouse/Container が停止していることを `SHOW WAREHOUSES` などで確認する。未決着の操作・対象表・権限・監査のクエリ ID・表の件数と代表値・Iceberg のスナップショット/メタデータ位置を控える。
3. **更新前のバックアップを取る**。
   - **Cloudflare**: Account DO の復旧地点、D1 の復旧地点とエクスポート、Iceberg の表 UUID・メタデータ・スナップショット、参照中の R2 オブジェクト、監査名前空間、配布版、鍵の版を同じ地点に対応させ、独立した保管先へ保全する。
   - **ネイティブ**: `node deploy/native/stack.mjs backup "$instance" "$archive" "$key"` で停止後の全ボリュームを暗号化アーカイブにする。アーカイブと鍵は別の保護された場所に置き、空環境への復元で手順を確認する。作業領域の平文 tar と `.staging-*` の扱いを既存 README に従う。
4. **環境別の順序で更新する**。
   - **Cloudflare**: 既存の[配布手順](../../deploy/cloudflare/README.md)に従う。内部の管理用経路へ移行する場合は **凍結 → 旧外部経路の停止 → 対象照合 → 凍結解除** の順を守り、旧経路と内部経路を混在させない。D1 の移行を先に適用し、MaintenanceDO の v2 移行と管理用イメージを含む Warehouse Worker、その名前付き `MaintenanceEntrypoint` を参照する Edge の順にデプロイする。`deploy/cloudflare/config.mjs` の既存生成経路と `workers_dev = false` を維持する。
   - **ネイティブ**: 新しいコミットから `deploy/native/build.sh` で固定タグのイメージを作り、旧タグを残す。開発用の `compose.yaml`/`up.sh`/`env.sh`/`s3.json` ではなく、配布用の `deploy/native/stack.yaml` と `stack.mjs up` を使う。未知の制御スキーマ版では起動を止める。更新後のファイルを旧版で開かない。
5. **更新後を照合する**。入口を管理者だけに戻して再ログインし、権限、表と行、履歴、監査配送、操作 ID、未決着操作を確認する。失敗時は入口を閉じたままにし、更新前のバックアップと互換な版で別の空環境へ戻す。更新後に書き込みを受け付けた場合は旧版・旧環境へ単純に戻さず、[書込み再開後照合](#resume-reconcile)を行う。

<a id="restore"></a>

## 空の環境へ復元

元環境は削除・上書きせず保持する。復元先は未使用の名前・ID・プロジェクトを使い、入口を閉じたまま照合が終わるまで公開しない。

1. **復元先を分離する**。
   - **Cloudflare**: 復元のたびに新しい16バイトの `ACCOUNT_RESTORE_ID`（小文字16進32桁）を用意し、新しい結果用 R2 バケットと新しい表 UUID を使う。元カタログと表 UUID を併存させず、元環境を保持する手順（[cloudflare-restore.md](cloudflare-restore.md)）に従う。
   - **ネイティブ**: 未作成のインスタンスディレクトリを指定し、`stack.mjs restore` の新しいプロジェクト ID と専用ボリュームを使う。既存プロジェクト・ボリューム・インスタンスを上書きしない。アーカイブと鍵は別々の保護された場所から用意する。
2. **正本・認証・データを同じ時点へ戻す**。
   - **Cloudflare**: 隔離した復元先で Account DO・D1・Iceberg メタデータ・データ・監査を同じ地点へ戻し、D1 の復元先にだけ `deploy/clear-auth.sql` を適用する。`ACCOUNT_RESTORE_ID` を指定して既存の `config.mjs` で設定を生成し、認証秘密を交換する。Account DO は旧セッション失効を正本へ一度だけ追記する。同じ復旧作業中だけ同じ復旧 ID を使う。
   - **ネイティブ**: `node deploy/native/stack.mjs restore "$restored" "$archive" "$key"` は全体の認証に成功してから空の専用ボリュームへ展開し、SQLite の整合性・正本の連番・セッション失効を確認する。認証秘密を更新し、Web・OAuth・端末認可・署名鍵・結果ページを破棄し、利用者・外部 ID・権限・操作台帳は残す。エラー終了したアーカイブや `RESTORING` が残る環境では起動せず、原因を解消して別の空の名前で再試行する。
3. **秘密と入口を確認する**。メール認証では発行者を維持するため `PUBLIC_URL` を切替前後で同じ値にし、OIDC のコールバック URI と発行者を維持する。新しいホストで登録待ちになった場合は、権限を再付与する前に発行者と利用者 ID を照合する。復元先の入口は管理者だけに制限し、元環境には書き込ませない。
4. **照合してから公開する**。再ログイン後、事前に控えた表と行、権限、履歴、監査、操作 ID を照合する。`SHOW OPERATIONS` と Iceberg の証跡を照らし、必要なら `ALTER OPERATION '<ID>' RECONCILE` を実行する。Pipelines は過去履歴だけでなく新規書き込みが履歴へ現れることも確認する。未決着やカタログとの不一致が残る間は公開・書込み再開・GC・削除を保留する。失敗しても元環境と元データは削除しない。

<a id="resume-reconcile"></a>

## 書込み再開後の照合（旧環境へ単純に戻さない）

復元先や更新後の環境で書き込みを再開した後は、**旧環境へ単純に戻す・接続先を切り戻す・バックアップで上書きする操作を行わない**。再開先を正本として固定し、両環境の差分を照合してから確定する。

1. **正本を固定する**。書込みを再開した環境と再開時刻、版、復旧 ID、最後に確認した操作 ID・監査位置を記録する。旧環境は読み取り専用または停止のままにする。両環境で書き込みを受け付けた疑いがある場合は、直ちに両方の入口と定期実行を止め、データと証跡を上書きせず保持する。
2. **差分を集める**。両環境から次を同じ条件で取得する。
   - 操作 ID・クエリ ID・監査イベント ID と時刻、未決着操作（`SHOW OPERATIONS`）。
   - Iceberg の表 UUID・メタデータ位置・スナップショット、参照中のファイル、行数と決定的なチェックサム。
   - Cloudflare は Account DO 正本、D1 の認証・権限・操作台帳、監査名前空間、Pipelines の配送遅延。ネイティブは SQLite/PostgreSQL の正本と認証、S3/Lakekeeper のカタログ、監査履歴。
   - 3F第8.2版の検証では[復旧手順](../adr/0007-runtime-recovery.md#第8版の復旧と終了判断)を適用。未決着・復元損失・消去対象の自動再投入は禁止。中間版だけなら再消費せず公開義務を照合。打切り後は同一配備を再開しない。現行版の保証外。
3. **操作を分類して確定する**。再開時刻より後の書き込みがどちらにあり、欠落・重複・不明がないかを分類する。
   - 正本に確定した書き込みだけがある場合は、旧環境を不用意に再開せず保持・凍結する。
   - 通常の再送条件を満たし、再送が必要な場合は、同じ操作 ID・同じ SQL・同じ実行条件で再送し、二重反映がないことを結果・Iceberg 証跡・監査で確認する。未決着は `SHOW OPERATIONS` と物理証跡を照合し、必要なら `ALTER OPERATION '<ID>' RECONCILE` を実行する。
   - 両環境に確定した書き込みがある場合や不明な操作がある場合は、自動でマージ・上書きせず、正本を一つに決めて差分を明示的に再適用するか、両環境を保持したまま保留して調査する。不明な間は削除・GC・公開・旧環境の撤去を止める。
4. **記録と後処理**。正本、再開時刻、差分、再適用した操作 ID、未解決事項、照合結果を秘密なしで記録する。旧環境を残す場合は読み取り専用で凍結し、不要になったことを確認してから[安全な撤去](#teardown)で専用資源だけを削除する。

<a id="teardown"></a>

## 安全な撤去

撤去は復旧・照合・証跡保全より後に行う。共有アカウント資源・共有バケット・共有カタログ・他環境の資源は削除しない。書込み再開後に旧環境を残している場合は、照合完了まで撤去しない。

1. **対象と事前確認**。環境、プレフィックス、インスタンス ID、作成した専用リソースの一覧を記録する。共有の Cloudflare アカウント設定・共有 R2/S3 バケット・共有カタログ・他インスタンスのボリュームを対象に含めない。復元先や照合用の正本がまだ必要か、未決着操作や保全すべき証跡がないかを確認する。
2. **書き込みと稼働を止める**。
   - **Cloudflare**: 必要なら `ACCOUNT_MAINTENANCE_FROZEN=1` / `CONTAINERS_HALT=1` と既存の停止スイッチを使い、Task・Pipe・GC・Workflow・Cron の新規実行を止める。実行中の文を終え、`SHOW WAREHOUSES` と Container の稼働が0台であることを確認する。入口のカスタムドメイン・Access・`workers.dev` 相当を閉じ、監査 Pipelines の配送完了を待つ。
   - **ネイティブ**: `node deploy/native/stack.mjs stop "$instance"` でエッジとサービスを停止する。開発用 `compose.yaml` やホスト全体の Docker 操作を使わない。
3. **保持・出力と撤去対象を分ける**。必要なデータ・監査・操作台帳・バックアップ・復号鍵を別の保護された場所へ保全し、鍵とアーカイブを別保管にする。未決着操作（`SHOW OPERATIONS`）や復元中の印（`RESTORING`）がある場合は撤去しない。
4. **専用資源だけを順に削除する**。
   - **Cloudflare**: Edge Worker とカスタムドメイン/Access → Warehouse Worker（MaintenanceDO・管理用 Container イメージを含む）→ Workflows/Queues → Pipelines のストリームと Iceberg sink → 専用 D1 → 専用結果 R2 → 専用 Basin Catalog と専用データ R2（他テーブルが参照していないことを確認し、未完了 multipart upload を中止して残存オブジェクトを確認）→ 専用の秘密・API トークン。Basin Catalog は purge だけでは R2 ファイルが残ることがあるため、専用バケットの残存物を別途確認する。
   - **ネイティブ**: そのプロジェクトのラベルが付いたコンテナ・ボリューム・ネットワークだけを削除し、専用イメージタグとインスタンスディレクトリを削除する。`docker prune` や他プロジェクトの資源、開発用 compose のボリュームを操作しない。鍵・バックアップは保持方針に従い別途扱う。
5. **残存確認と記録**。Cloudflare の Worker/DO/Container・D1・R2・Basin・Pipelines・Workflows・トークン、ネイティブのコンテナ・ボリューム・ネットワーク・イメージ・ディレクトリを一覧して0件を確認する。請求・使用量の画面で残存料金がないか確認し、削除した資源・残した資源・日時・担当・証跡を記録する。撤去後に旧環境へ戻さない。

## ガイド付きチェックリストと回帰試験

同じ手順をローカルで確認できる。ガイドはネットワーク・サービス・Docker を操作しない。

```bash
node scripts/stage3d-package-guide.mjs lifecycle --env cloudflare --phase update
node scripts/stage3d-package-guide.mjs lifecycle --env cloudflare --phase restore
node scripts/stage3d-package-guide.mjs lifecycle --env cloudflare --phase resume
node scripts/stage3d-package-guide.mjs lifecycle --env cloudflare --phase teardown
node scripts/stage3d-package-guide.mjs lifecycle --env native --phase resume
node --test scripts/stage3d-package.test.mjs
```

回帰試験は、配布物の許可リスト・未追跡実装の包含・秘密/作業成果物の除外・改ざん検出・両環境の必須ファイル・Apache-2.0 表示、Deploy ボタンの実 origin と静的ガイドテンプレート（`wrangler.jsonc`・`public/index.html`）の独立配備条件・秘密入力/外部依存なし、ガイドの設定検証と dry-run、Compose 再現検査、更新/復旧/照合/撤去ガイドの必須手順を確認する。実サービス操作、実ブラウザー、統合起動、本番外の実環境試験は本書のローカル検証範囲外。

## 3Fの開始と受入

復元時間と実効構成を09cの試行ごとに固定する。[第8.2版の証跡手順](../measurements/stage-3f-controls.md)を適用する。Cloudflare本番検証・課金は保留。

[第8.2版の個人開発手順](../measurements/stage-3f-personal.md)に従い、開発者本人が開始と完了を別々に承認する。既存の受入範囲と製品要件を維持し、00a正式採取・Cloudflareの本番検証と課金は保留する。
