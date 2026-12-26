# 段階3A　出口判定と独立再レビュー

2026-12-26 JST ｜ [正式計画](../plans/stage-3.md) ｜ [着手前の再現記録](stage-3-baseline.md) ｜ [互換仕様](../spec/snowflake-compat.md)

**3A 通過。** ローカル6項目合格。[管理者役による実画面確認](stage-3a-admin/README.md)を踏まえ、2026-12-26 JST に利用者が3件を正式に受け入れた。MCP 同意先の名称・接続先表示と、Task・Pipe の状態・次回予定・最終実行結果一覧は [3D-01](../plans/stage-3.md#3d-01-の追加受入条件) に移管した。3B 着手可。本番配備と公開は判定対象外。

## 判定の根拠

下記の個別記録は各担当が作業時点で観測した結果。後続の修正と統合試験については本書を優先する。

| 項目 | ローカル判定 | 独立レビューで確認した挙動と境界 |
|---|---|---|
| [3A-01](3a-01.md) R3-01 | 合格 | 所有ロールの移転・削除・置換で予定を消し、明示再開まで新規の定期起動を止める。既に起動した処理は台帳で決着する |
| 3A-01 R3-02 | 合格（仕様範囲内） | 直接・タグのマスク列を新しくクラスタリング対象にする操作を拒否。ロール別の集約・副問い合わせ・Secure UDF の値、アクセス履歴と可視性を確認。既存の物理順序は後付けマスクで検出・並べ替えない |
| 3A-01 R3-09 | 合格 | DB・スキーマ複製先は Task 停止、Pipe 一時停止、次回予約なし。元だけが予約されることをコアで確認。両環境で複製後の独立した書込みと権限を回帰確認 |
| [3A-02](3a-02.md) | 合格 | メールとローカル OIDC 専用構成で要求範囲、許可後の権限、拒否・中止・再ログイン、埋込み・キャッシュ制御、通常ログインを HTTP 境界で確認。管理者の画面受入は別途必要 |
| [3A-03](3a-03.md) | 合格 | 送信前の中断、送信可能な状態の保護、再照合反復、同じ ID の再送、GC 解放。旧予約では期限超過、UUID 欠落、元の主体が不明な場合も確認。下記の復旧手順を参照 |
| [3A-04](3a-04.md) | 合格 | 仮想時計で空・既取込のみ各1,500周期。新規用エンジン照会と空振りの永続記録は各0。初版は到着時に空の Pipe も起動するため、対象 ID のみ記録する方式に修正。混在・再起動・旧ログ・監査再送を再確認。ストレージの一覧取得は残る |
| [3A-05](3a-05.md)・[キャッシュ](3a-cache.md) | 合格（対応範囲内） | 下記の結果照合を参照 |
| [3A-06](3a-06.md) | 合格 | CI でサーバーを事前構築。実 Task 子プロセスの異常終了後に別 PID で再起動。模擬 GC 子と実 AccountService で途中停止後は旧計画を再送せず再計画。実 GC の通常動作と Task のコミット直後からの再開は両環境で確認。実 GC 子の強制終了と GitHub Actions 上の実行は未確認 |

## SQL の結果照合

- **SAMPLE**　0% は0行、100% は全行。合成2,000行の25%抽出を単体試験の許容範囲で確認。中間率の結果は再利用しない。行数指定・方式指定・シード付きは拒否する。
- **VARIANT**　JSON null、文字列、SQL NULL、通常値を区別する。列と定数、通常ビューと Secure View、説明計画の型選択を確認。両エッジでは管理者と読取りロールでビューの結果を照合した。
- **関数**　DECODE の NULL 同士、IFF の NULL 条件、DATEADD の月末、DATEDIFF の負数と1970年以前、戻り型と不正引数を確認。履歴の16進変換を内部関数へ分離。旧アップロード用の INSERT VALUES 内では16進リテラル表現を内部関数に変換する。
- **レビューで修正した誤答**　`RLIKE('abc','b')` は部分一致の真から偽に、LISTAGG の0件・全 NULL は NULL から空文字に変更した。[RLIKE の仕様](https://docs.snowflake.com/en/sql-reference/functions/rlike)・[LISTAGG の仕様](https://docs.snowflake.com/en/sql-reference/functions/listagg)。さらに同じ SELECT に昇順と降順を並べると、Wrangler 側で降順が `a-b` のはずが `b-a` になる事象を2回観測。個別の集約が値と順序キーを保持し、結合後に独立に整列する修正を再レビューした。両エッジの実 SQL と複数パーティション・グループの試験で期待値と一致。大きな集約では保持する値とキーの分だけメモリを使う。性能の上限測定は含まない。
- **関連指摘**　MERGE の整数式の桁あふれ、型別名、gzip CSV の直接読取りは専用試験で確認。CTAS の DATE は対応し、TIME・TIMESTAMP は明示拒否。UPDATE FROM・DELETE USING・分割表への書込みも明示拒否。分割表は合成 Iceberg メタデータで検証。実カタログの Stream 差分・保持、権限とポリシー、UDF の実行ロール別結果、アクセス履歴の既存契約を回帰確認した。仕様上の詳細は[対応表](../spec/snowflake-compat.md)を参照。

## 版と再実行条件

- 基点 `dd713b67f03c3b99fb9aafe02e8bcfc4f70d192c` に未コミットの変更を加えた。着手前の計画・再現資料8ファイルはハッシュ一致を確認後、正式計画の状態欄のみ更新。macOS arm64、Rust 1.97.1、Node 26.13.0、pnpm 12.23.0。ローカルの Lakekeeper、SeaweedFS、PostgreSQL と合成アカウントを使用した。
- コード・テストの識別値は 69ファイルで `d9e8b68dc0bd90dadab934518564727995bcf2533e9c2dd1b5165cc1cedf08c0`。`git ls-files -mo --exclude-standard -- .github crates scripts apps` の重複を除きパス昇順に、パスのバイト列、NUL、ファイル内容の SHA-256（生バイト）を連結した SHA-256。文書と生成物を除く。
- OpenCode が実装・試験追加・指摘修正を担当。Codex が差分と試験を独立に確認し、修正後に再レビューした。11セッション、修正を含む20回の委任。CLI の JSONL と匿名化した session export を照合し、898件のメッセージ ID で `opencode-go/deepseek-v4.1-flash#max` の一致、再依頼のセッション継続、ID の重複0を確認。初回 SQL 担当は当初の範囲を越えて `crates/sql/src/viewcols.rs` も編集した。ビュー列の型推論に必要な変更と確認し、再依頼で明示的に対象に含めた。テスト用の一時ファイルは残っていない。

| 再実行手順（リポジトリ直下） | 観測 |
|---|---|
| `rtk cargo test --workspace --locked --no-fail-fast` | 854件合格、失敗0、除外7。初回は分割表の試験が Tokio 未起動で失敗。非同期化後に確認。除外7件のうち3件は結合試験で別に実行。計測用3件と Lakekeeper の30分失効試験は未実施。ローカルの Apple リンカーから unwind 領域のサイズ警告あり |
| `rtk cargo fmt --all -- --check`、`rtk cargo clippy --workspace --all-targets -- -D warnings`、`rtk git diff --check` | 合格 |
| `rtk cargo build -p shirokuma-server`、`rtk apps/edge/scripts/build-core.sh` 後に `rtk pnpm typecheck`、`rtk pnpm test` | 型検査合格。711件合格（Edge 552、Warehouse 57、CLI 23、Web 70、契約9）。Edge の live・本番・規模測定3件と別プロセス前提の契約7件は通常実行では除外。Node・プロセス14件は全件実行。自動停止と日次上限の試験で実時間に依存する失敗が各1回あり、仮想時刻で境界直前と到達時を検査するよう修正。これら4ファイルを別途69件再実行して合格 |
| ローカル設定を `source deploy/native/env.sh` で読み、`rtk cargo test --locked -p shirokuma-engine --test dml --test stream --test variant --test recovery --test recovery_resend --test clone --no-fail-fast` | 74件合格。通常の Cargo 実行でカタログ未設定時に処理を省略する試験も対象。5件の除外は上段の内数 |
| `rtk proxy env CHROME_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" SHIROKUMA_BROWSER_TEST=1 SHIROKUMA_GC_PREBUILT=1 bash scripts/contracts.sh` | 完走。通常542、OIDC 19、管理者19ステップで両環境一致。追加したタグ・SQL 契約、Chrome での操作、CLI、再起動と再送、物理履歴、MCP、Stream、Task、リソースモニターも合格 |
| `rtk proxy env SHIROKUMA_GC_PREBUILT=1 LH_TEST=ingest bash scripts/stage-contracts.sh`、同じビルドで `LH_TEST` を gc、stream、task、resource-monitor、clone、merge、routines に切り替えて `rtk bash scripts/gc-contracts.sh` | 両環境で合格。GC 試験の保存量は両環境で 6,786 → 2,244、現行行を保持。Task のコミット直後停止からの再開でオフセット更新と子実行は各1回 |

各行の件数は重複するため合算しない。ブラウザ試験は Workbench・CLI との結合を含む。MCP の新しい同意画面全体の目視受入には数えない。

## 復旧に関する再レビューと残工数

- 旧予約の期限と UUID 欠落に対処し、照合した管理者を元の実行者として扱わないようにした。アダプターのライブラリ・ingest・recovery・replica で98件合格。旧形式と GC 解放の根拠は[専用試験](../../crates/adapters/cloudflare/tests/recovery.rs)にある。
- 初回の結合試験は未送信の再照合後も RUNNING を期待して失敗。管理者が中断したケースと、その前に同一 ID で再送するケースを分離。試験内の参照範囲の誤りを修正し、停止位置の別名変換も取り除いた。[再送ケース](3a-contract.md)を両環境で再実行。未送信の中断後は変更0件、再送側は UPDATE・DELETE 各1コミット、INSERT SELECT は物理行 ID 2件、列変更は既存ファイル・行 ID を保持。停止・再開時の台帳と物理履歴の両方を照合した。
- 3B の復元対象には旧予約と元の主体、送信境界、非公開表、隔離・リース、Pipe の旧ログと対象指定ログ、監査再送、Task のオフセットを含める。管理者確認3件は受入済み。3B 以降は空環境への復元、外部接続、本番継続運転の実測が残る。初期の18〜25人週から機械的に差し引ける実績はなく、3B の保存形式と復元手順を確定後に再見積もりする。

## 管理者の受入記録（2026-12-26 正式受入）

確認者は Codex（管理者役）、判断者は利用者。対象版・環境は[実操作記録](stage-3a-admin/README.md)を参照。証跡内の判断待ち表記は操作時点の記録として保存する。

- [x] **同意**　メール・OIDC で許可時のみ読取り能力を取得。拒否・中止でコード発行なし。識別性の改善は 3D へ。
- [x] **複製**　DB・スキーマの両複製先で再開前の出力0、再開後は各処理1件。Task の停止は履歴・出力とコア試験で確認。次回予定の直接表示は 3D へ。
- [x] **復旧**　未決着3件から0件、回収保留1,167から0バイト。反復再照合、同一 ID 再送、GC 完了を確認。

後続変更が根拠に影響する場合は該当項目を再検証する。
