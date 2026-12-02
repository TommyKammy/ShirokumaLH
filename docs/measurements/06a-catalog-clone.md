# 06a カタログの互換性とCLONEの方式（ローカル）

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画06a（ローカルで確かめる範囲） |
| 日時 | 2026-11-30 |
| 版 | ブランチ `feat/stage0-06a-catalog-clone`。DataFusion 54.2.0、iceberg-rust 0.11.0、Lakekeeper v0.15.1、SeaweedFS 4.55 |
| 環境 | ローカル。Colimaのプロファイル `shirokumalh` 上の `deploy/native/compose.yaml` |
| 対象 | `crates/engine/src/clone.rs`、`crates/engine/tests/clone.rs` |
| 条件 | 性能は測っていない（受け入れ条件の確認だけ）。【本番】（Basin Catalog）は 2026-12-01 に確かめた（下記「【本番】Basin Catalog」） |

## 結果

**計画06aの受け入れ条件はすべて合格**（ローカル・【本番】とも）。テーブル単体のCLONEは3方式ともLakekeeperとBasin Catalogで合格し、台帳を通したデータベースのCLONEの条件（下記「台帳を通したCLONE」）も両方で合格。**採る方式はregisterTable**（下記「【本番】Basin Catalog」）。

複製元は、仕様書 §7.2の条件どおり、次をすべて含む。

1. (ID, NAME, REGION) で作り、3行を入れる（順序番号1）
2. `ID = 2` の等値削除（順序番号2）
3. `ID = 2` をもう一度入れる（順序番号3。2の削除より新しいので見える）
4. スキーマ進化: NAME（列ID 2）を消し、SCORE（列ID 4）を足す。列IDに欠番ができる
5. パーティション仕様の変更: REGIONで分割する仕様（仕様ID 1）に変え、分割した行を足す

| 条件 | registerTable | ファイルの追加 | コピー | テスト |
|---|---|---|---|---|
| 元と複製先の結果が一致する（削除済みの行が復活せず、入れ直した行が消えない） | 合格 | 合格 | 合格 | `clone_by_*` |
| 複製先が新しいテーブルUUIDを持ち、`shirokuma.` の印は今回の子要求のものだけ | 合格 | 合格 | 合格 | 同上 |
| 元と複製先を独立に更新できる | 合格 | 合格 | 合格 | 同上 |
| 元を回収した後も複製先を読め、更新できる | 合格（共有ファイルを残す） | 合格（共有ファイルを残す） | 合格（共有なし） | 同上 |
| ファイルを追加する方式で、各ファイルの順序番号が元と同じ | — | 合格 | — | `adding_files_keeps_the_source_sequence_numbers` |
| 過去の時点（スキーマ進化の前）を複製すると、その時点のスキーマと行になる | 合格 | 合格 | 合格 | `cloning_a_past_snapshot_restores_its_schema` |
| 古い仕様の元の列が現在のスキーマから消えていても、ファイルを追加する方式で複製できる | — | 合格 | — | `adding_files_handles_a_spec_whose_source_column_was_dropped` |

テストが不具合を検出できることも確かめた。ファイルを追加する方式で、すべてのファイルを同じ順序番号で追加するように変えると、`clone_by_adding_files` が結果の不一致で失敗する（等値削除の適用範囲が変わる）。

## 分かったこと

- **Lakekeeperは、作成の要求の列IDとパーティション仕様のIDを振り直す。** 列ID (1, 3, 4) と仕様ID 1 で作成を送ると、(1, 2, 3) と仕様ID 0 になる。一方、作成の後のコミットの `add-schema`・`add-spec` は、送ったIDをそのまま保つ。そこで、ファイルを追加する方式では、複製元の最初のスキーマと仕様で作り、残りを `add-schema`・`add-spec` で積み直す。積み直した後に、スキーマと仕様がIDごとに元と一致することを確かめ、違えば `FEATURE_NOT_SUPPORTED` で止める。
- **古い仕様の元の列が、後のスキーマで消えていることがある。** ファイルを追加する方式では、(1) 仕様を積み直すときに、その元の列をすべて含むスキーマを一時的に現在にしてから `add-spec` を送る（Lakekeeperは現在のスキーマで仕様を検査し、元の列がなければ `400` を返す）、(2) マニフェストを、元のマニフェストを書いた時のスキーマで書き直す（現在のスキーマでは、古い仕様のパーティションの型を作れない）。なお、このような表は、iceberg-rust 0.11 のスキャンでは読めない（古い仕様の元の列を現在のスキーマに探してエラーになる）。テストでは、複製先の各ファイルの仕様ID・順序番号が元と一致することを確かめた。
- **過去の時点を複製するときは、その時点のスキーマを複製先の現在のスキーマにする**（3方式とも）。
- **ファイルを追加する方式では、順序番号を元のまま残さなければならない。** 等値削除は「自分より小さい順序番号のデータ」にだけ効くので、すべてを同じ順序番号で追加すると、削除が効かなくなり、削除済みの行が復活する。マニフェストの各ファイルに元のデータの順序番号を書き、スナップショットの順序番号を元の時点のもの（どのファイルの順序番号以上）にした。Lakekeeperはこれを受け付ける。
- **registerTable** はLakekeeperの `/v1/config` の `endpoints` に載っていて、使える。登録するメタデータファイルには、新しいテーブルUUID・新しい場所・今回の証跡を入れ、元の `shirokuma.` のプロパティ・メタデータの履歴・統計を除き、複製する時点とその祖先のスナップショットだけを残す。データファイル・削除ファイル・マニフェスト・マニフェストリストは、元の場所のものを指したまま。
- **回収はShirokumaLHが参照を数えて行う。** ゼロコピーの2方式では、複製先が元の場所のファイル（registerTableではマニフェストリストとマニフェストも）を参照する。カタログに消させると（`purgeRequested=true`）、複製先が読めなくなる。そこで、カタログからは `purgeRequested=false` で外すだけにし、元が参照するファイル（全スナップショットのマニフェストリスト・マニフェスト・データファイル・削除ファイルと、メタデータファイル）のうち、生きているテーブルが参照しないものだけを消す（`Engine::collect_table`）。
- **コピーの方式の複製先は分割しない。** 段階0の書き込み（計画05a）が、分割した表に書けないため。スキーマは複製する時点のものを使う。
- **段階0の書き込みは、分割した表に書けない**（計画05aの制限）。テストで分割した表を作るために、任意の仕様のデータファイルを追加するコミット（`Engine::append_data_files`）を加えた。
- **Lakekeeperの `/v1/config` は `idempotency-key-lifetime: PT30M` を広告する**（Lakekeeper v0.15.1）。冪等キーの再送で返る応答の種類は、計画05bで採取する。

## Basin Catalog（旧R2 Data Catalog）について文書から分かったこと

レビューの指摘どおり、R2 Data Catalogは**Basin Catalog**に改称された（既存のAPIは当面動く）。2026-11-30時点の公式文書から読めたこと。

| 項目 | 文書の記述 |
|---|---|
| 自動の保守 | compactionとsnapshot expirationは任意で有効にする。カタログ単位・テーブル単位で無効にできる（`wrangler basin catalog compaction disable` など） |
| 孤立ファイルの削除 | 自動では行わない（手動の `remove_orphan_files` だけ） |
| `DROP TABLE` | カタログから外し、R2のデータファイルは残す。`PURGE` を付けると消す |
| registerTable、削除ファイル、format v3、冪等キー | 記述なし。【本番】で確かめる |

ゼロコピーの方式を本番で採るには、Basin Catalogで (1) registerTableか、IDを保つ `add-schema`・`add-spec` が使えること、(2) 削除ファイルを含むマニフェストを受け付けること、(3) 自動の保守を無効のままにできることを確かめる。

## 【本番】Basin Catalog（2026-12-01）

| 項目 | 内容 |
|---|---|
| 環境 | Cloudflareのバケット `shirokumalh-stage0`（場所は自動）にBasin Catalogを有効にした。エンジンは開発機（macOS）で動かし、R2のAPIトークン（Admin Read & Write、対象はこのバケットだけ）でカタログにつなぎ、ストレージの資格情報はカタログに払い出させた（`SHIROKUMA_CATALOG_VENDED_CREDENTIALS=true`）。手順は `docs/ops/production-06a-basin.md` |
| 版 | ブランチ `main`（`40d17cc`）のエンジン。iceberg-rust 0.11.0 |

**結果: すべて合格。** ローカルと同じテストを、環境変数だけを変えて流した。

| テスト | 件数 | 結果 | 時間 |
|---|---:|---|---:|
| `crates/engine/tests/clone.rs`（3方式、削除ファイル・スキーマ進化・パーティション仕様の変更、順序番号、過去の時点、消えた元の列） | 6 | 合格 | 197秒 |
| `crates/engine/tests/clone_ledger.rs`（台帳を通したデータベースのCLONE、結果不明・未公開・`REVOKE` 直後・登録の応答の喪失） | 13 | 合格 | 427秒 |
| `crates/engine/tests/recovery.rs`（作成・列の変更・DMLの結果不明からの復旧、証跡の掃除） | 19 | 合格 | 224秒 |

`/v1/config` から分かったこと（`scripts/basin-probe.sh`）:

| 項目 | Basin Catalog | Lakekeeper（参考） |
|---|---|---|
| `register`（registerTable） | 対応（`POST /v1/{prefix}/namespaces/{namespace}/register`） | 対応 |
| 資格情報の払い出し | 対応（`GET .../tables/{table}/credentials`） | — |
| `idempotency-key-lifetime` | **広告しない**（冪等キーに対応しない） | `PT30M` |
| 広告するエンドポイント | 25個（テーブル・名前空間・ビュー・`transactions/commit`・`tables/rename`・`metrics`） | — |

### 採る方式: registerTable

仕様書 §7.2の順序（registerTable → ファイルの追加 → コピー）で、最初の方式が両方のカタログで使えるので、**registerTableを採る**。理由:

- 元と複製先の結果が一致し、独立に更新でき、元を回収した後も読める（両カタログで合格）。
- カタログへの書き込みが1回で済む。Basin Catalogは、書き込みが続くと `429 TooManyRequestsException`（「too many write requests for this catalog」）を返す（後片付けで見た）。作成の後に `add-schema`・`add-spec` とファイルの追加を積み重ねる方式より、制限に当たりにくい。
- ファイルの追加は、registerTableを広告しないカタログのための第2の方式として残す。コピーは、共有できない場合（別のバケット・別の管轄など）の最後の手段。

前提（ゼロコピーで共有したファイルを守るため）:

- **自動の保守を無効のままにする。** Basin Catalogは、カタログを有効にした時点で **compactionが有効**（`interval: 1h`、`target_size_mb: 128`）だった（文書の「任意で有効にする」と違う）。snapshot expirationは無効だった。APIで両方を無効にした（`POST /accounts/{id}/r2-catalog/{bucket}/maintenance-configs`）。snapshot expirationを有効にすると、元のテーブルの古いスナップショットとともに、複製先が共有するファイルが消される。段階1では、起動時にカタログとテーブルの保守の設定を確かめ、有効なら止める（または警告する）。
- **ファイルの回収はShirokumaLHが参照を数えて行う**（ローカルと同じ。カタログからは `purgeRequested=false` で外す）。
- **冪等キーがない。** 結果が分からなくなった要求は、証跡（テーブルのプロパティ・スナップショットの `shirokuma.op.*`、物理名・テーブルUUID）で照合する。台帳と復旧のテストはこの方法で両カタログとも通った。計画05bでは、Basin Catalogを「冪等キーで不成立を立証できない」カタログとして扱い、自動で決着できない範囲を結果不明で止める。

### 運用で分かったこと

- **トークンにIPの制限を付けられない。** Basin Catalogのサーバーは、利用者のトークンでR2を操作する（テーブルの作成の時のファイルの一覧など）。トークンに開発機のIPだけを許す制限を付けると、カタログのサーバー（Cloudflareのネットワーク）からのR2の操作が `AccessDenied` になり、カタログが `424 Failed Dependency` を返す。絞り込みは、対象のバケットと有効期限で行う。
- **Cloudflareは、Pythonの既定の `User-Agent` を断る**（`error code: 1010`）。道具には名前を付ける。
- **書き込みの頻度に制限がある**（`429`）。待ってやり直す。
- **`purgeRequested=true` の後もファイルが残った。** テストが作った79個の名前空間と119個のテーブルを消した直後に、バケットには626個（0.9 MB）のオブジェクトが残っていた。**約17時間後（2026-12-02）も626個とも残っていた**ので、Basin Catalog は Iceberg REST の `purgeRequested=true` でファイルを消さないと判断した（文書は `DROP TABLE ... PURGE` でファイルを消すと書く）。ShirokumaLHはゼロコピーのため `purgeRequested=false` を使い、参照を数えて自分で回収するので、回収の方式には影響しない。`scripts/catalog-cleanup.py` は、残るテーブルのないディレクトリのファイルを Cloudflare の API で消すようにした（`--orphans` で以前の残りも探す）。
- テストの実行で作ったものは、`scripts/catalog-cleanup.py` で一覧にしてから消した（名前空間は0個になった）。

## 台帳を通したCLONE（データベースのCLONE）

`Coordinator::clone_tables`（`crates/engine/src/operations/clone_ops.rs`）で、複製するテーブルごとに子要求を持つ1つの操作として行う。すべての子要求が確定したら、公開の時点で再認可して1回で公開する。子要求は送る前にすべて「未送信」で記録し、確定しなかった子要求（不成立・結果不明）が出たら残りを取り消す。registerTableの方式では、登録するメタデータファイルを先に書き、その場所と新しいテーブルUUIDを子要求の本文に記録してから登録する。

| 条件（計画06aのローカルの受け入れ条件） | 結果 | テスト（`crates/engine/tests/clone_ledger.rs`） |
|---|---|---|
| すべての子要求が確定すると1回で公開される（3方式） | 合格 | `cloning_tables_publishes_once_when_every_child_commits` |
| 「確定・結果不明・未送信」の混在が公開されず、すべての対象が保護される | 合格。2つ目の子要求を「送信した可能性あり」にした直後に止めると、操作は実行中のまま、何も回収の手順に渡さず、作ったテーブルが残る。再送すると、2つ目は証跡がないので結果不明、3つ目は取り消しになり、操作は結果不明のまま止まる | `a_mix_of_committed_unknown_and_unsent_is_not_published` |
| 「確定・終端の失敗・未送信」の混在で「未公開で終了」になり、作ったテーブルが回収の手順に渡り、共有ファイルが残る | 合格（registerTable・ファイルの追加）。2つ目の物理名に別の要求のテーブルを置いて409で不成立にすると、3つ目は取り消し、1つ目が回収の手順に渡る。それを回収しても複製元を読め、別の要求のテーブルには触れない | `a_mix_of_committed_failed_and_unsent_ends_unpublished` |
| 複数のテーブルのCLONEで、最後の子要求の成功の直後に `REVOKE` すると「未公開で終了」 | 合格。3つとも確定した後、公開の時点の再認可が失敗し、3つとも回収の手順に渡る。権限を戻して再送しても公開しない | `revoking_after_the_last_child_ends_unpublished` |
| registerTableの登録の応答を落としても、複製元の印と取り違えず、物理名・テーブルUUID・子要求IDで照合できる | 合格。複製先には今回の子要求の印だけがあり、UUIDは登録の前に記録したものと一致する。再送で確定し、残りを送って公開する | `a_lost_register_response_is_reconciled_by_name_uuid_and_evidence` |
| 同じ物理名・同じ証跡でも、記録したUUIDと違うテーブルは自分の登録とみなさない | 合格（結果不明のまま止まる）。UUIDの照合を外すと、このテストが失敗することも確かめた | `a_table_with_another_uuid_is_not_taken_as_the_registration` |
| カタログの保守の前後で、未照合の証跡（スナップショットと `shirokuma.op.*`）が残る | 合格（保守として、証跡の掃除を結果不明の前後で実行）。Lakekeeperは自動の保守をしない。Basin Catalogの自動の保守（compaction、snapshot expiration）は、【本番】でAPIから無効にでき、無効のまま台帳のテストが通った（compactionは既定で有効だった） | `a_mix_of_committed_unknown_and_unsent_is_not_published` |

| 空のデータベース・スキーマのCLONE（テーブル0個）も、再認可を通れば公開される | 合格 | `an_empty_clone_is_published` |
| 存在しない時点の指定は、何も送らずに `TIME_TRAVEL_DATA_NOT_AVAILABLE` で不成立（結果不明にしない） | 合格（3方式） | `a_missing_snapshot_fails_before_anything_is_sent` |
| 送信した可能性のある子要求が残っている間の再送は、世代を進めず、残りの未送信を取り消して結果不明にする | 合格 | `a_retry_keeps_the_epoch_while_a_child_may_have_been_sent` |
| 0行のコピー（スナップショットができない）と、スナップショットのない複製元のファイルの追加も、応答を失った後に照合で確定する | 合格 | `lost_responses_of_empty_copies_and_add_files_are_reconciled` |
| 作成だけ済んだテーブルは、証跡があっても確定にしない | 合格 | `a_pending_clone_is_not_taken_as_done` |
| 複数のテーブルを作ったCLONEの証跡の掃除は、すべてのテーブルで消し終えるまで完了にしない | 合格 | `evidence_cleanup_of_a_clone_covers_every_table` |

補足:

- **複製を終えた印は証跡の値で表す。** registerTableは、登録するメタデータに最初から `clone` を入れる。ファイルの追加とコピーは、作成の時に `clone-pending` にしておき、最後のコミット（ファイルの追加のコミット、スキーマの積み直しのコミット、行を書いた後のプロパティのコミット）で `clone` にする。応答を失った子要求は、値が `clone` のときだけ確定にする（`Engine::find_cloned`）。コピーで、行のコミット（証跡を持つスナップショット）まで済んで印が `clone-pending` のまま止まった場合は、照合で印を進めて確定にする。テーブルを作らない空のCLONEは、証跡の掃除を待たない。
- **台帳（core）の変更:** 決着していない操作が確定させたテーブルは、どの子要求のものでも回収しない（`may_reclaim`）。証跡の掃除は子要求ごとに記録し、すべてのテーブルで終えたら操作の掃除を完了にする（`mark_table_evidence_cleaned`）。子要求のない操作を公開待ちにする `ready_without_children` を加えた。
- 台帳の公開済みの版の組（`PublishedVersion`）は1つのテーブル分しか持てないので、データベースのCLONEでは公開の版の組を記録していない。制御プレーン（Account DO。計画07）で、作った各テーブルを公開するときに記録する。
- 障害の注入に「n回目で止める」（`Faults::arm_nth`）を加えた。特定の子要求で止めるため。
- `/v1/config` の `idempotency-key-lifetime`（Lakekeeper: `PT30M`）は採取した。冪等キーの再送で返る応答の種類は、計画05bで採取する。

## 再現の手順

```bash
deploy/native/up.sh
source deploy/native/env.sh
cargo test -p shirokuma-engine --test clone --test clone_ledger -- --nocapture
```
