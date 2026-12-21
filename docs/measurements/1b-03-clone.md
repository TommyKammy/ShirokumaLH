# 1B-03 CLONE・DROP・UNDROP・SWAP WITH

2026-12-21（日本時間）。[段階1の計画](../plans/stage-1.md#1bの計画)と[互換仕様](../spec/snowflake-compat.md) §4.3、§7.2〜7.4 に沿って、ローカルの Lakekeeper と SeaweedFS に接続した。Workers は Wrangler、ネイティブは Node と Rust のプロセスで試験した。

## 判定

**1B-03 のローカル受け入れ条件に合格。** [計画06a](06a-catalog-clone.md) で選んだ Iceberg REST の `registerTable` を使う。ウェアハウスを必要とする行コピーへの自動切り替えは行わない。過去の時点を選べるのは単独テーブル。スキーマ・データベースの過去指定は `FEATURE_NOT_SUPPORTED` になる。

| 確認項目 | 観測結果 |
|---|---|
| テーブルの版 | `TIMESTAMP`、`OFFSET`、`STATEMENT` と `AT`／`BEFORE` で選択した行を比較した。初回 INSERT の直前は空で、そこに挿入しても元の3行は変わらない。列変更の前の名前と型を復元し、同一フィールド ID に現在のマスクが掛かる。現在のポリシーに必要な列がない場合と引数名が過去の列名に重なる場合は、登録前に `POLICY_VIOLATION` で拒否した。 |
| ゼロコピー | [実表試験](../../crates/engine/tests/clone.rs)でデータファイルのパス、パーティション仕様 ID、順序番号が一致した。作成証跡は複製元から分離し、内部の行 ID を維持した。再接続時に別の UUID を拒否し、SELECT * で利用者の列だけが返った。既存の等値削除とスキーマ進化の試験も実行した。 |
| スキーマ・データベース | 子を1表でも読めない利用者の要求は全体を拒否した。付与後、複製したスキーマの所有者は MAKER、子の2表は元の ACCOUNTADMIN。子の個別付与を引き継ぎ、元の FUTURE GRANTS は引き継がなかった。完全修飾名で元表を参照するビューも複製した表の変更を読めた。ポリシーとマッピング表は複製しない。 |
| テーブルの付与 | MAKER がウェアハウスの USAGE を持たない状態で複製し、停止中のウェアハウスは停止を維持。所有者は MAKER。READER は COPY GRANTS 付きだけ読め、複製先の FUTURE GRANTS を受ける FUTURE_R は両方を読めた。 |
| 行とマスク | MAKER には ID 1、3 のマスク済み行、READER には ID 2 の元の値が見えた。複製先への INSERT 後は MAKER に ID 4 が増え、READER は ID 2 のまま。元のマッピング表を変更すると READER に 1、3、4 が見え、マッピング表の名前を SWAP しても同じ ID の表を参照した。元のマスク本体の変更も反映された。 |
| 依存と保持 | 複製先の所有者でも APPLY だけではマスクと行制限を外せない。ポリシー所有者の SHOW POLICY REFERENCES に32桁の対象 ID と理由、削除後の期限が出て、不可視の表名・種類・列は NULL。元表の割り当てを外しても、保持中の複製先が元のポリシー・マッピング表・親スキーマの削除を防いだ。UNDROP 後にも保護を確認した。 |
| DROP と UNDROP | 3種類の HISTORY で dropped_on を確認した。同名での再作成は成功し、名前が使用中の UNDROP は OBJECT_ALREADY_EXISTS。直近の削除から順に復元し、保持0日の表は復元不可。削除済みの表の所有ロールを削除すると、復元した表の所有者が DROP ROLE の主ロールに移った。 |
| SWAP WITH | 両方の所有権がなければ拒否。データベースをまたぐ表・スキーマと、データベース同士で照会結果を確認した。同一操作 ID で表の SWAP を2回送っても入れ替えは1回。 |
| 共有ファイルの回収 | [定期回収試験](../../apps/edge/test/gc-contract.mjs)で、保持0日の元表を DROP して回収した後も複製先から ID 8 を取得できた。両環境の保存量は 4,488 バイトから 2,244 バイトに減った。 |

## 中断と復旧

[正本の処理](../../crates/adapters/cloudflare/src/account/clone.rs)は、権限と名前を確かめて全体を予約し、各表の版と登録先を記録してから、子ごとに送信と照合を行う。すべての確認後に元の実行者の権限と定義を再確認し、一度に公開する。元表のスナップショットと複製先の保存場所は回収処理から保護する。

[正本の再起動試験](../../apps/edge/test/clone.test.ts)では、カタログ応答を模擬して次の境界を確認した。

- 送信の記録前に中断した準備は管理者の照合で取り消せる。遅れて届いた準備結果から登録は始まらない。
- 最初の登録応答を失うと階層全体が非公開のまま GC を保留した。再起動後、管理者の照合で1表目を再送せず、2表目を登録して全体を公開した。2表目が拒否された場合は部分公開しなかった。
- 元の SELECT を取り消してから照合すると `ENDED_UNPUBLISHED` となり、未公開の表は回収対象になった。
- 同じミリ秒内の複数の DROP は正本の記録順で復元した。親の保持期限の1ミリ秒前には依存を保ち、期限到達後は定期回収を待たずにポリシーを削除できた。

初回から UUIDv7 の操作 ID を指定すると、応答喪失後に同じ SQL、操作 ID とロール・名前の文脈で再照合できる。管理者は `ALTER OPERATION '<操作ID>' RECONCILE` を使える。送信した可能性があり登録の証跡も拒否の確証もない場合は `UNKNOWN` を維持する。証跡が取れるまでアカウントのファイル回収は保留される。

## 回帰試験

- `cargo test --workspace` は423件成功、通常実行の対象外は7件。書式、依存関係、Clippy も通過した。最初の実行は並行ビルド中に文書テストで `shirokuma_engine` の読み込みに失敗した。再実行では文書テストを含めて終了コード0を確認した。
- `pnpm typecheck` と `pnpm test` は成功。347件成功、10件スキップ、1件 TODO。通常実行でスキップする契約試験は下記の専用実行に含めた。
- `SHIROKUMA_BROWSER_TEST=1 bash scripts/contracts.sh` は成功。Workers とネイティブの SQL 530手順、OIDC 19手順、管理操作19手順が一致した。ブラウザ、CLI、MCP、再起動後の復旧も確認した。今回の CLONE と回収の専用試験はこの568手順の外で実行した。

## 再現と運用

ローカル開発用のカタログとストレージを起動してから実行する。回収試験は専用の一時アカウントで実際に登録解除とファイル削除を行う。

```sh
LH_TEST=clone bash scripts/gc-contracts.sh
bash scripts/gc-contracts.sh
pnpm --dir apps/edge exec vitest run test/clone.test.ts
(source deploy/native/env.sh && cargo test -p shirokuma-engine --test clone)
```

- [共通の SQL 試験](../../apps/edge/test/clone-contract.mjs)では、Workers は専用の管理経路、ネイティブは `ENGINE_COMMAND` の `--clone` でメタデータを扱う。開発用の共有エンジンでは内部の `/v1/clone` を使う。これらの内部経路は公開しない。
- Cloudflare 配布構成では [1B-02 の管理プロセスと専用設定](1b-02-gc.md#再現と運用)を使う。設定のない環境では物理表の CLONE は実行できない。Basin Catalog と R2 での実稼働確認、自動メンテナンス無効時の共有ファイル保護は 1B-10 の対象。今回、Cloudflare 本番の設定変更・デプロイは行っていない。
