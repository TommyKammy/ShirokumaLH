# 05a Copy-on-WriteのDMLと障害の試験

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画05a |
| 日時 | 2026-11-29 |
| 版 | ブランチ `feat/stage0-05a-cow-dml`。DataFusion 54.2.0、iceberg-rust 0.11.0、Lakekeeper v0.15.1 |
| 環境 | ローカル。`deploy/native/compose.yaml`（Lakekeeper＋SeaweedFS＋PostgreSQL）。台帳の時刻の境界は固定の時計（`crates/core/tests/operation.rs`） |

## 受け入れ条件

すべて合格。仕様書 §3.6.8 のうち、冪等キーの再送に依るもの（元の要求の遅延成功、同じ操作IDの同時の再送、再送の403と409、復旧処理の応答の喪失）は計画05bで確かめる。

| 条件 | 結果 | テスト |
|---|---|---|
| 制限付きロールの `DELETE`／`UPDATE` の後も、見えない行が所有者から全件読める | 合格。見える行だけが該当し、見えない行と変更しない列は元の値のまま書き戻る | `crates/engine/tests/dml.rs` の `restricted_delete_and_update_keep_invisible_rows` |
| 利用者の式にはマスク後の値、変更しない列には元の値（仕様書 §8.4） | 合格。マスク列への `WHERE` は元の値で一致せず、`SET email = email` はマスク後の値を書く | `user_expressions_see_masked_values` |
| Merge-on-Readの削除ファイルがある表を書き換えても、削除済みの行が復活しない | 合格。等値削除のある2つのファイルのうち1つを書き換え、もう1つと削除ファイルはそのまま引き継ぐ | `merge_on_read_deletes_are_not_resurrected` |
| ポリシーを満たさない行の `INSERT` と、見えない範囲へ移す `UPDATE` が文全体のエラーになり、何もコミットされない | 合格（`POLICY_VIOLATION`。スナップショットが変わらない） | `writes_that_violate_the_row_access_policy_commit_nothing` |
| 同時に2つのコミットを競わせると、片方がエラーになり、データが壊れない | 合格。片方が `COMMIT_CONFLICT`、表はもう一方の結果だけになる | `concurrent_commits_do_not_corrupt_the_table` |
| 行アクセスポリシーのある表への `TRUNCATE`・`INSERT OVERWRITE` の拒否 | 合格（`FEATURE_NOT_SUPPORTED`）。ポリシーのない表ではどちらも使える | `truncate_and_overwrite_are_rejected_on_row_access_tables` |
| 永続化の直後での停止 | 合格。受付・借用・子要求・応答の後のどこで止めても、再送（2回）で一度分に収束し、Icebergの履歴に証跡のあるスナップショットが1つだけ | `crates/engine/tests/recovery.rs` の `stopping_after_each_persistence_converges_to_one_execution` |
| 送信の境界の2か所での停止 | 合格。「送信した可能性あり」に移した直後・送る前に止めると、結果不明のまま隔離される（余分な隔離。再実行・借用の解放・回収が起きない）。送った直後・応答の前に止めると、証跡で確定になる | `a_claimed_but_unsent_request_stays_unknown_and_quarantined`、`a_lost_response_is_settled_by_evidence_at_the_original_version` |
| 列の追加の直後での停止 | 合格。列と論理型が一組だけ残る | `adding_a_column_and_stopping_leaves_one_column` |
| 列の削除の直後での停止 | 合格。削除した列の値を公開済みの（古い）版で読め、Copy-on-Writeは `OPERATION_OUTCOME_UNKNOWN` で拒否され、再起動しても値が失われない | `dropping_a_column_and_stopping_keeps_its_values` |
| 物理変更済み・未公開 | 合格。物理的なコミットの直後の `REVOKE` で、公開済みの組だけが見え（`DESCRIBE` に当たる公開済みの組と `SELECT *`）、同じ表の変更が止まり、再起動しても同じ。権限を確かめ直した公開で決着する | `a_physical_change_revoked_before_publication_keeps_the_published_columns`、`crates/core/tests/operation.rs` の `a_physical_schema_change_is_quarantined_until_published` |
| 単一の `CREATE TABLE` での公開待ちと公開の断念 | 合格。子要求の成功の直後の `REVOKE` で「未公開で終了」になり、テーブルが公開されずに回収の手順に渡る。公開のトランザクションの応答だけを落とすと、公開の記録との照合で確定になる。最初の応答を落とすと、物理名と印でテーブルを見つけてテーブルUUIDを結び付ける | `create_table_*`（engine）、`create_table_revoked_before_publication_ends_unpublished`・`create_table_whose_publication_response_was_lost_is_committed_by_the_record`（core。カタログの再認可と公開を同じ変更で行う） |
| 証跡の掃除の失敗 | 合格。掃除を3回続けて失敗させ、後続のDDLの後に再開すると、証跡が残らず、証跡のプロパティの大きさが元に戻る。未決着の操作の証跡と、台帳が知らない証跡は消さない | `evidence_cleanup_resumes_after_repeated_failures`、`cleanup_keeps_the_evidence_of_unsettled_operations` |
| 操作IDの期限と未来の時刻の境界 | 合格。ちょうど5分先は受け付け、5分と1ミリ秒先は `OPERATION_ID_CLOCK_SKEW`。IDの時刻＋30日ちょうどでは記録が残り、その1ミリ秒後以降は同じIDを新しい操作として実行しない（`OPERATION_ID_EXPIRED`）。31日目に未決着で40日目に決着した操作は、その間ずっと照会でき、決着から7日間は一覧に出る | `crates/core/tests/operation.rs` |
| 期間を延ばした後の古いIDの再送 | 合格。記録を消した後に30日から60日へ延ばしても、受け付ける最古の時刻は戻らず、同じIDの再送で書き込みが増えない | `extending_the_period_after_purge_does_not_accept_the_old_id_again` |
| 決着できない操作は結果不明のまま止まり、再実行・予約の解放・回収が起きない | 合格（冪等キーによる自動の決着を使わない05aの既定。カタログが冪等キーに対応しない場合と同じ） | `a_claimed_child_is_never_treated_as_unsent`（core）、`a_claimed_but_unsent_request_stays_unknown_and_quarantined`（engine） |

このほか、操作Aの確定の後に別の書き込みBが進み、その後にAを再送で決着させた場合に、Aの確定した版がBを含まないこと（§3.6.8）、送る前に失敗した書き込みの再送が最初のエラーを返し再実行しないこと、同じ操作IDで内容が違う要求の拒否を確かめた。

## 終端の記録の大きさと保存量

- **終端の記録**（`encode_terminal_record`）: 子要求1つのDMLで **98バイト**（実行主体の名前が9バイトの場合）。内訳は、操作ID 16、要求のハッシュ 16、実行主体（長さ2＋名前）、種類と状態 2、受付と決着の時刻 16、テーブルUUID 16、結果の要約（長さ2＋数字）、子要求ごとに17（ID 4、状態 1、スナップショット 8、schema ID 4）。実行主体の名前を32バイトとしても約120バイト。
- **30日分の見積もり**: 記録を消せるのは「IDが重複防止の期間（30日）を過ぎ、かつ決着から7日」の後なので、決着の早い操作では保持は約30日。SQLiteの行とインデックスの負担を記録の2倍（約250バイト／件）と見積もると、次のとおり。

  | 1日の書き込み | 30日分の件数 | 保存量 |
  |---|---|---|
  | 1,000 | 3万 | 約7.5 MB |
  | 10,000 | 30万 | 約75 MB |
  | 100,000 | 300万 | 約750 MB |
  | 1,000,000 | 3,000万 | 約7.5 GB |

  Durable ObjectのSQLiteの上限（1つのDOあたり10 GB）に対し、1日10万件までは1割未満に収まる。1日100万件では上限に近いので、その規模ではアカウントのDOから操作の記録を分ける（操作IDの範囲でDOを分ける）必要がある。段階0の判定（計画10）では、想定する書き込みの規模と合わせて判断する。決着前の操作は要求本文（コミットの本文。マニフェストのパスなど数KB）を持つので、未決着の件数が増えると上の見積もりより大きくなる。

## 実装

- **台帳**（`crates/core/src/operation.rs`。ゼロ依存・`no_std`）: 操作と子要求の状態機械。送信の境界（「送信した可能性あり」への比較と交換）、担当の世代（再送で引き継ぐと、古い担当は子要求の追加と送信の取得に失敗する）、決着（証跡で確定、元の要求への直接の拒否で不成立、それ以外は結果不明）、公開（公開済みの版の組を進めることと操作の確定を同じ変更で行う）、物理変更済み・未公開の隔離、書き込みの借用と回収の判定、保持（受け付ける最古の時刻を単調に進める）、終端の記録。テーブルの作成の公開は、コアのカタログの公開と台帳の確定を同じ変更として行う（`publish_create`）。
- **スナップショットのコミット**（`crates/engine/src/snapshot.rs`）: iceberg-rust 0.11 には、データファイルを取り除く操作（overwrite・row delta）がなく、コミットに `Idempotency-Key` を付けられない（計画03の記録）。そこで、マニフェストとマニフェストリストをiceberg-rustの公開の書き手で書き、Iceberg RESTのコミットの本文を自前で作る。取り除くファイルを含むマニフェストだけを existing／deleted で書き直し、ほかのマニフェスト（削除ファイルのマニフェストを含む）はそのまま引き継ぐ。要件はテーブルUUIDと `main` の現在のスナップショット。`INSERT` もこの経路に移した（本文を台帳に永続化してから、同じ本文を送れるようにするため）。
- **DML**（`crates/engine/src/dml.rs`）: 生の読み込み（削除ファイルを適用した後、ポリシーの前）を、ファイルの番号と位置の隠れた列付きで返すプロバイダを作り、書き込みの対象の名前で、ポリシーで包んで登録する。利用者の `WHERE` と `SET` の右辺は、その包みに対して1回の問い合わせで評価する（対象を参照する副問い合わせも表全体を見る）。該当した行を持つファイルだけを読み直し、該当した行を除くか、代入する列を差し替えて書く。`UPDATE` 後の行と `INSERT` する行は、行アクセスポリシーを生の新しい値で評価して、すべて見えることを確かめる。
- **書き込みの担当**（`crates/engine/src/operations.rs`）: 台帳を1手ずつ永続化しながら、受付 → 借用 → 準備 → 子要求の記録 → 送信の境界 → 応答の記録 → 借用の解放、と進める。再送では、決着済みなら最初の結果を返し、送信した可能性のある子要求は証跡（スナップショットのsummaryまたはテーブルのプロパティ）で決着させ、見えなければ結果不明のまま止める。送る前に止まった子要求は、記録した不変の本文をそのまま送る。子要求の記録の前に止まった操作は、世代を進めて最初から実行し直す。台帳の保存先はメモリ（Account DOの代わり）で、各永続化の直後と送信の前後で処理を止められる。

## 実機で分かったこと（Lakekeeper v0.15.1）

- **要件の不一致の409**: 応答の `error.type` は、Iceberg RESTの仕様の `CommitFailedException` ではなく `CatalogCommitConflicts`（メッセージは `Requirement failed: Branch or tag main's snapshot has changed`）。元の要求への直接の応答では、この2つを「拒否（何も変わっていない）」とし、それ以外の409（処理中など）は結果不明とする。再送の応答の分類は計画05bで、カタログとエンドポイントごとに決める。
- 自前で組み立てたスナップショット（`total-*` のsummaryを省いたもの）、等値削除のマニフェスト、`remove-properties` によるプロパティの削除を、そのまま受け付けた。

## 計画との違い・残したこと

- **DMLの対象の列の修飾**: 外側の走査は隠れた名前の生の読み込みを、対象の表の名前（別名があれば別名）で参照する。外側の式の `DB.S.T.ID`・`S.T.ID` は走査の別名で修飾し直す。副問い合わせの中の完全な修飾は、内側の表を指しうるので書き換えない（副問い合わせから外側の対象を相関で参照するときは、表の名前か別名で修飾する）。利用者の副問い合わせからの対象の参照は通常の包みを指し、隠れた列を見せない。
- **`MERGE`** は段階1Bに回した（計画どおり）。`DELETE ... USING`、`UPDATE ... FROM`、結合を含むDMLも未対応（`FEATURE_NOT_SUPPORTED`）。
- **書き換えの単位はファイル**: 該当した行を持つファイルを丸ごと読み直して書く（1ファイルずつメモリに載せる）。1つのファイルを複数の読み込みに分ける計画（大きなファイルの分割）は、位置を数え直せないので、今は拒否する。ファイルの大きさと分割の扱いは計画06cのTPC-Hで見直す。
- **書き込み後の検査で拒否した書き込み**のデータファイルは、借用のプレフィックスの下に残り、操作の決着（不成立）で回収の手順に渡る。回収処理そのもの（二段階の削除）は計画06aで作る。
- **予約**（`COPY INTO` の入力ファイル、Streamの区間）は、該当する文がまだないので台帳に持たせていない。持たせる場所は、操作の借用と同じ（決着まで解かない）。
- **冪等キー**: 子要求には、カタログが有効期間を広告していれば証跡から作ったキーを付けて送り、期限を最初の送信の時刻から決めて記録する。期限内の再送による自動の決着は、計画05bでカタログごとの設定として入れた（[05b-catalog-recovery.md](05b-catalog-recovery.md)）。
- **台帳の正本**はまだメモリ上（`LedgerStore`）。Account DOへの永続化は計画07で、同じ台帳の型をcore.wasmから使う。
