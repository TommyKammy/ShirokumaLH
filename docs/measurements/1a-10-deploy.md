# 1A-10 デプロイと契約テストの拡充

2026-12-14。空の Compose プロジェクトとローカルの Workers で確認した。Cloudflare 実アカウントへの初回導入・一式の復旧を 1A-11 の本番判定にまとめるため、この時点では 1A-10 の受け入れを継続とした。

2026-12-21 のオーナー判断により、新規 Cloudflare アカウントへの初回導入は未実施のまま対象外とした。既存アカウント内の専用環境への配布、更新、空の復元先への移送を確認し、変更後の範囲で 1A-10 の判定を完了した。Cloudflare 実測は [1A-11 の判定](1a-11-exit.md)と[空の環境への復元と更新](1a-11-restore.md)に記録した。以下は 1A-10 時点の結果。

## 実施した試験

| 対象 | 観測結果 |
|---|---|
| [ネイティブ配布](../../deploy/native/README.md) | 開発用の3サービスと異なるプロジェクト、ボリューム、鍵、ポートで起動。Web の取得、試験用 OIDC、ユーザー登録、管理者と閲覧者、Iceberg の表、監査履歴を確認した。 |
| 1A-09 からの更新 | 旧版 33f5e88 のエッジと WASM で準備した正本に版管理表がないことを確認。更新後の版は1。旧セッションが使え、行を読み取れた。元の操作IDで INSERT を再送しても1行のままになり、元のクエリIDが履歴に残った。 |
| [停止バックアップ](../../deploy/native/snapshot.mjs) | 更新前の状態を暗号化し、別のプロジェクトと新品の3ボリュームに復元した。旧 Web Cookie は401、旧 SQL トークンでのセッション参照と SQL は OBJECT_NOT_FOUND。再ログイン後の閲覧者は1行を取得でき、INSERT は拒否された。復元前の操作IDでの再送と履歴照合も通過。既存先への上書き、末尾の変わったアーカイブ、復元未完了の起動は拒否された。 |
| [Cloudflare 配布](../../deploy/cloudflare/README.md) | Wrangler 4.168.0 の dry-run で両 Worker をバンドル。ローカル D1 で認証と CLI の移行2件を適用し、2回目の未適用は0件。復元用 SQL も実行。ローカルの Account DO は複製後に旧トークンを拒否し、再ログイン後は同じ復元IDで再起動しても新トークンだけを許可した。 |
| [共通契約](../../scripts/contracts.sh) | Wrangler とネイティブで SQL 441、OIDC 19、管理者19の計479手順が一致。両環境でブラウザ、CLI 実行ファイル、公式 MCP クライアント、書き込みの障害復旧を確認。ローカルの Workers はネイティブのエンジンを利用した。 |

## 再現と残る判定

- [CI](../../.github/workflows/ci.yml) の契約ジョブは `SHIROKUMA_BROWSER_TEST=1 scripts/contracts.sh` を実行する。Container ジョブに配布物、ローカル D1・DO、Compose 起動・バックアップ・復元の試験を追加した。毎回の Compose 試験は同一版の再起動。旧版を使う場合は [test.sh](../../deploy/native/test.sh) に `LH_PREVIOUS_IMAGE` を指定する。
- [Lakekeeper の実時間試験](../../crates/engine/tests/recovery_resend.rs) は開発用の Lakekeeper 0.15.1 を起動後、`source deploy/native/env.sh` を実行し、`cargo test -p shirokuma-engine --test recovery_resend recovery_after_real_lakekeeper_expiry -- --ignored --exact --nocapture` で行う。広告された期限30分を超えてから、応答喪失と送信前停止の両方を再照合し、同じキーで再送しないことを検査する。通常の CI では固定時計の境界試験を使う。
- 外部 IdP、新規 Cloudflare アカウントでの初回導入、Basin・Pipelines の実書き込みと反映時間、DO・D1・カタログ・オブジェクトと鍵の一式復旧、費用と再起動の測定は未実施。空の物理ホストへの OS・Docker の導入も今回の計測範囲に含めていない。仕様書 §9 の全文との対応は出口判定で照合する。
