# 3A 管理者受入のための実操作記録

2026-12-26 17:03〜17:08 JST ｜ 操作者 Codex（管理者役） ｜ [出口判定書](../stage-3a-exit.md)

**判定案は3件とも機能面で受入可。正式な受入は利用者の判断待ち。** 特に同意先の表示と定期処理の次回予定について、画面単独での識別性まで必須とする場合は以下の制限を確認してほしい。

| 確認事項 | 実測 | 画面での制約 |
|---|---|---|
| MCP 同意 | 2構成で各4経路を操作。許可した場合のみ読取り権限を取得 | 同意先はクライアントID表示。アプリ名・リソースURLの表示なし |
| DB・スキーマ複製 | 明示再開前の複製先は Task も Pipe も出力0。再開後は各1件 | Pipe の停止は確認可。Task の停止フラグと両者の次回予定は画面で直接確認できず |
| 未決着操作 | 未決着3件→0件、回収保留1,167→0バイト。再照合2回と再送で重複なし | 送信前後とも INSERT は「実行中」。表示だけで送信の有無を断定せず、IDごとに再照合する |

## 1　MCP の同意

同じクライアントでログイン中止 → 拒否 → 同意画面で中止 → 再ログインして許可の順に操作。いずれも戻り先の state が一致した。最初の3回は各構成で `access_denied`、認可コードなし。拒否後も中止後も同意が再表示された。許可時の表示は登録したクライアントIDと一致し、要求・画面・付与範囲・MCP の `whoami` はすべて `openid sql:read`、能力は `["read"]` のみだった。

| 構成 | Chromeの操作前画面 | MCPで確認した利用者 |
|---|---|---|
| メール | [ログイン](mail-allow-login.png)・[拒否前](mail-deny.png)・[中止前](mail-cancel.png)・[許可前](mail-allow.png) | QA423CBE |
| OIDC 専用 | [ログイン](oidc-allow-login.png)・[拒否前](oidc-deny.png)・[中止前](oidc-cancel.png)・[許可前](oidc-allow.png) | REVIEWER |

[操作結果8件](consent.jsonl)。同意先はテストクライアントの動的登録結果と照合した。一般利用者が英数字のIDだけで接続先を判断しにくい点は改善候補。

## 2　稼働中の定期処理を含む複製

[元のTaskを再開](resume-source.png)し、自動取込中の Pipe とともに [DB](db-clone.png) と [スキーマ](schema-clone.png) を複製した。各ステージに異なる1行CSVを [CLIでPUT](files.jsonl)。実時間15秒を設定上の1分とし、ネイティブの常駐処理を1秒周期で動かした。各セルは Task 出力行数 / Pipe 出力行数。

| 観測点 | 元 TEST_A.S | スキーマ TEST_A.FORK | DB TEST_B.S |
|---|---:|---:|---:|
| [再開前の1回目](before.png) | 1 / 1 | 0 / 0 | 0 / 0 |
| [再開直前](before2.png) | 2 / 1 | 0 / 0 | 0 / 0 |
| [再開後に停止して集計](counts-final.png) | 4 / 1 | 1 / 1 | 1 / 1 |
| 取込値 | 101 | 102 | 103 |

- [元とスキーマ複製先](paused.png)・[DB複製先](db-paused.png) の `SHOW PIPES` で元だけ false、両複製先は true。[再開前履歴](history-before2.png)は元の成功2件のみ。
- ACCOUNTADMIN で [スキーマのTask](resume-task.png)・[Pipe](resume-pipe.png)、[DBのTask](resume-db-task.png)・[Pipe](resume-db-pipe.png) を明示再開。[スキーマ](resumed.png)・[DB](db-resumed.png) の Pipe は false に変化した。再開直後は集計中にも実行が進んだため、全6処理を停止して [履歴](history-final.png) と出力を突合した。
- [実行済みの予定時刻](schedule.png)で元の15秒間隔と複製先の初回実行を確認。[SHOW TASKS](no-tasks.png) は HTTP 501。未実行の次回予定が空であることは [3A-01のコア試験](../3a-01.md) を補助根拠とする。画面で直接読めたのは実行済みの履歴と出力である。

## 3　未決着操作の保護と再照合

[試験用停止点](fixture.jsonl)で実際のカタログ書込みの前後と列追加の応答喪失を作り、同じ永続データで通常のネイティブサーバーを再起動した。[操作の確認](pending.png)で3件と [回収保留1,167バイト](limits-pre.png)を確認。送信済みの表への別の追加書込みは [OPERATION_OUTCOME_UNKNOWN](fence.png) で拒否された。新しいIDで元の要求を再実行していない。

各行で「再照合を確認」を押し、対象IDとウェアハウスを確認して「再照合する」を実行。2回目はワークシートから同じ ALTER OPERATION を実行した。

| 対象 | 初期状態 | 確認ダイアログ | 1回目 | 2回目 |
|---|---|---|---|---|
| INSERT 送信前 | [RUNNING](pre0.png) | [操作ID末尾 ddc1](confirm0.png) | [FAILED](result0.png) | [FAILED](twice0.png) |
| INSERT 送信後 | [RUNNING](pre1.png) | [末尾 4fee](confirm1.png) | [COMMITTED](result1.png) | [COMMITTED](twice1.png) |
| 列追加の応答喪失 | [UNKNOWN](pre2.png) | [末尾 5236](confirm2.png) | [COMMITTED](result2.png) | [COMMITTED](twice2.png) |

- 送信前の FAILED は管理者が未送信を確認して中断した期待状態。[再照合前](data-pre.png)・[2回目の後](data-post.png)・[同一ID再送後](after-retry.png)で送信前0行、送信済み2行のまま。[列追加](after-retry-col.png)も EXTRA が1列だけ。
- [元の実行者によるAPI再送](retry.jsonl)は未送信分が COMMIT_CONFLICT、送信済み分は2行の結果を再取得、列追加は成功。初回の送信済み応答を検証側が誤ってJSONとして読んだため、Arrow対応後に同じIDで再確認した。
- [回収保留0バイト](after-retry-limits.png)、最古の未決着時間なし。[台帳抜粋](journal.json)の版222・223で証跡を記録し、224・225でGC開始・完了。[再起動後の常駐ログ](collector.txt)で3件削除、その後の延期2回と次周期の完了も確認した。

## 証跡の範囲

[WorkbenchのSQL・応答71件](workbench.jsonl)と各ログの時刻はUTC、本文はJST。画像はPlaywrightで実際に操作したChrome 159の画面。確認用の仮想データのみ。接続情報、パスワード、認可コード、トークンは保存対象外。基点 dd713b6、[出口判定書](../stage-3a-exit.md)と同じ未コミットの製品・試験コード。ローカルのネイティブ版、Lakekeeper、SeaweedFS、PostgreSQL、既存のテスト用OIDC発行者を使用。発行者に合成利用者の login_hint を指定し、OAuth の戻り先のみテスト用に受けた。本番・実IdP・Wranglerでの管理者実操作は対象外。

GCの公開処理と重なった表作成は409となり、作成状況を踏まえ IF NOT EXISTS で再試行した。セッション開始も一度エラー画面になり再ログインで回復した。後者の原因は未確定。旧形式予約や書出しの個別分岐は今回の画面試験には含めず、[復旧試験記録](../3a-03.md)に分けた。確認用プロセスは停止済み。正式な受入、配備、3B開始は行っていない。

[証跡ファイルのSHA-256](SHA256SUMS)
