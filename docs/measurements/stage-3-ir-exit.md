# 段階3 追加是正と独立再レビュー

2026-12-27 JST ｜ [計画](../plans/stage-3.md) ｜ [独立レビュー原票](stage-3-independent-review.md) ｜ [総合判定](stage-3-exit.md)

## 判定

**IR-01〜05 は5件ともローカル是正完了。追加回帰2件も解消。** 2026-12-27 JST に Codex が候補 `923511a50f24` のローカル技術判定を合格とした。今回の再レビュー範囲で未解決の是正必須指摘はない。実装担当から独立した再レビューであり、第三者認証や利用者の受入を兼ねない。

**2026-12-27 JST に利用者が追加是正版 `923511a50f24` のローカル成果を正式に受け入れた。** 受入範囲は IR-01〜05 と全体回帰で検出した2件の是正およびローカル検証結果。3A と 3B〜3D の従来の正式受入を維持する。本番観測、本番接続、SF10 性能測定、本番初回導入、役割別の受入は別途合意する。段階3全体は保留、一般公開は不可。デプロイ、外部配布、署名、Git へのコミット・プッシュは行っていない。

## 対象と責任分担

3D の受入版は `8502680d4eec`、追加是正の受入版は `923511a50f24`。調査の基点は `dd713b67f` と着手時点の未コミット作業ツリー。着手前のファイルを保存し、追跡外のファイルも含めて変更を照合した。OpenCode が実装と指摘修正を担当し、Codex が計画、差分レビュー、独立した陰性試験、ブラウザー操作、全体回帰と技術判定を担当した。テストにはローカルの合成データ、テスト用 IdP と AI モックを用いた。

## 5件の再判定根拠

### IR-01　復元結果の照合

旧検証器の一時コピーで、実処理後の判定入力に限って再送結果、同数の表名、監査状態、拒否と許可行、AI エラーを変えても、Native 84件・Workers 83件が合格した。これは旧判定の見逃しを示す。保存したデータの破損を観測した事実はない。

[是正後の検証器](../../scripts/stage3b-restore-verify.mjs) ではロール名ごとに成功行、経路、列、操作 ID、倉庫名と倉庫 ID を照合する。再送時のクエリ ID と版は形式を検査する。7表の名前、監査の QUERY_ID・OPERATION_ID・ROUTE・EXECUTION_STATUS、権限拒否の 403 と理由、許可時の 200 と行値、AI 予算超過の 429 と理由・送信増分ゼロ、物理移送の対応表も確認する。

初稿は一般的な成功文を期待して両環境で各6件失敗した。ロール別の確定文に修正し、別ロールの成功行を受け付けない試験を追加した。[17種類の独立した単項目変更](stage-3-ir-local/restore-mutations.txt) はすべて正常入力で合格し、変更後に不合格。元環境から移送先、さらに第3環境へ移した結果は [Native 93件・Workers 92件](stage-3-ir-local/restore.json) が合格。旧167件とは判定内容が異なる。

### IR-02・03　Native 実画面での前後比較

別々の空環境で同じ手順を実行した。Chrome の運用概要から Task 履歴を照会し、クエリ追跡に本人の CLI と MCP で得た失敗 ID を入力した。各 ID の初回照会後、同じ利用者で SHOW WAREHOUSES を1,010回成功させて再照会した。時刻は [修正前](stage-3-ir-local/before.json) と [修正後](stage-3-ir-local/after.json) の記録では UTC、画面では JST。

| 操作 | 修正前 | 修正後 |
|---|---|---|
| 旧 Task を1回実行し、削除・同名再作成 | [旧履歴1件](stage-3-ir-local/before-fresh.png) | [0件](stage-3-ir-local/after-fresh.png) |
| 新 Task を1回実行 | [2件](stage-3-ir-local/before-new.png) | [新世代だけ1件](stage-3-ir-local/after-new.png) |
| CLI・MCP の直後 | [CLI 一致](stage-3-ir-local/before-early-CLI.png)・[MCP 一致](stage-3-ir-local/before-early-MCP.png) | [CLI 一致](stage-3-ir-local/after-early-CLI.png)・[MCP 一致](stage-3-ir-local/after-early-MCP.png) |
| 1,010回後 | [CLI 不一致](stage-3-ir-local/before-late-CLI.png)・[MCP 不一致](stage-3-ir-local/before-late-MCP.png) | [CLI 一致](stage-3-ir-local/after-late-CLI.png)・[MCP 一致](stage-3-ir-local/after-late-MCP.png) |

[一覧・詳細](../../apps/web/src/overview-model.ts) は固定長32桁の Task ID を使う。世代が替わると詳細の表示状態も分かれ、ID がないときは照会を止める。[履歴の検索](../../crates/sql/src/history.rs) は本人・期間の既存条件と ID を件数制限の前に適用する。追跡画面の「直近1,000件」という誤表示も差し戻して解消した。7日間の実時間経過や高負荷時の性能はこの比較で測定していない。

### IR-04　異なるエンジンでの更新と切り戻し

[更新検証](../../scripts/stage3d-upgrade.mjs) で着手直前に保存したローカルのエンジンとエッジで書き込み、停止してから是正版で再開。実行ファイルの SHA-256 と各段階を [更新記録](stage-3-ir-local/upgrade.json) に残した。前版のバイナリは着手時点のビルド成果物を使った。ソース配布版からのバイナリ再現性は検証していない。Workers はローカル Wrangler と実エンジンの組み合わせ。追加だけなら再適用でき、更新・削除があると適用前に拒否し、元と復元先の双方を保全する。

初稿では別の追加行でも拒否され得た。再レビューでは混在時の追加 ID 103 だけなら通ること、実際の更新・削除が各1件あることを先に確認した。Native・Workers 各29件が合格。混在差分の自動再適用は対象外。

### IR-05　CI と未実行の検出

[通常の CI](../../.github/workflows/ci.yml) に [4ジョブ](../ops/stage3-ir-ci.md) を追加。スクリプトの単体99件と隔離統合2件を分けた。最低件数2の隔離試験を一時コピーで欠落、スキップ、空ファイル、失敗に変えるとそれぞれ終了値1、正常な2件では0。専用 Compose の実起動・試験・撤去も確認した。

ビルド済み環境の合格後、未ビルドの作業コピーで1件失敗したため、更新 CLI は指定された前版を先に検査するよう修正した。配布物に含まれない過去の試験記録に依存していた検査も実装との直接照合に変更した。クリーンなソースと展開した配布版で CI 定義9件と単体99件が合格。[CI 実行手順のローカル集計](stage-3-ir-local/ci.json) には Python・ADBC・Flight SQL を含む。GitHub Actions は起動していない。Linux ランナー上の依存取得、DuckDB CLI の取得と実行結果は未確認。

## 全体回帰からの追加是正

- [EXPLAIN の型変換](../../crates/engine/src/vector.rs)。実カタログを使う初回回帰と独立した別カタログの両方で、`catalog.rs` の `explain_rewrites_vector_casts_once_and_rejects_direct_internal_calls` が `Unsupported SQL type VECTOR(FLOAT, 3)` で失敗した。着手前から内側の文で VECTOR 変換を後回しにする実装があり、準備済みの文を再変換しない処理と整合していなかった。変換を内側の文に一度だけ適用し、既存の内部関数拒否を保持した。既存の結合試験は変更せず合格。Native で VARIANT の JSON null・SQL NULL・数値と VECTOR の変換を同時に使い、通常照会・EXPLAIN・EXPLAIN ANALYZE の成功と3行の区別を [別途確認](stage-3-ir-local/types.txt) した。
- [ML の試験データ](../../apps/edge/test/ml-classification-contract.mjs)。NaN と Infinity は、同一列の有限小数をリテラルで与えた場合は挿入拒否、全て DOUBLE なら挿入成功を実測した。従来の混在データで拒否コードを検査し、学習拒否の試験用には有限15行と非有限1行を分けて挿入、16行を確認して既存の学習試験を実行した。極小値 ±1e-200 も文字列から DOUBLE に変換して値を保持した。ML 本体に変更はない。Native・Workers の分類と時系列で合格。

## 版と検証環境

[両配布物とマニフェストの SHA-256](stage-3-ir-local/archives.sha256) を記録した。候補 `923511a50f24` は各774ファイル。同じ作業ツリーから2回生成し、全ファイル一致、verify とチェックサム検証に合格。展開後、ロック固定のオフライン依存導入と Web・Edge・CLI のビルドを行った。Rust のバイナリと Wasm は作業ツリーの同一ソースから生成した。更新・復元・業務シナリオは展開した Native 版に開発用ローカル設定を別途用意し、Node と Wrangler 4.168.0 で実行した。開発用設定はアーカイブに追加していない。

OpenCode のセッション出力と実行記録を照合した。実装・差し戻し合計13回、6セッションで `opencode-go/deepseek-v4.1-flash#max` の不一致は0件。調査中に時間切れ後も継続した検索2本は該当プロセスだけを停止した。実装完了後の再レビューは Codex が担当した。

### 再実行時の注意点

- 開発用 SeaweedFS に新規ボリュームを割り当てられず、初回の PUT が失敗した。既存データを削除せず、使い捨ての隔離先に切り替えた。ステージ・AI SQL・アシスタントなどのローカル試験はスクリプトの一時コピーで接続先とその検査値を合わせた。AI SQL の10万件試験で発生した初回の HTTP 503 は隔離先で再発しなかった。既存開発環境の容量問題は解消を確認していない。
- Chrome は実機のインストール先を指定した。検証用サーバーの起動直後に接続できなかった試行は専用環境を作り直し、待機して再実行した。ML 試験で Workers 再起動による 503 があったため、途中の更新を再送せず新しい試験で最初から完走させた。
- 初回の並列 Vitest 実行はキャッシュ読込で ENOENT。直列と通常の `pnpm test` の両方を再実行して合格した。これらの一時的な失敗を合格数に含めていない。

## 回帰結果

[試験集計](stage-3-ir-local/regression.json) は再試行と重複実行を加算していない。開発用の実バイナリはローカルの対象別ビルドと workspace ビルドで異なるため、更新記録には実行時の SHA-256 を使った。

| 対象 | 観測結果 |
|---|---|
| Rust | 実カタログの `cargo test --offline --locked --workspace` は878件合格、失敗0件、通常除外7件。doc-test、fmt、全ターゲット Clippy（警告をエラー扱い）、ゼロ依存検査合格。WASI 4パッケージ383件合格。macOS デバッグリンクで従来の unwind テーブル容量警告あり |
| Rust 除外内訳 | 3件は停止・再開の契約から実行。Lakekeeper 期限切れ1件は実時間1,801秒で別途合格（並行して開始した VECTOR 修正前のビルド）。残りは行識別子の任意測定2件と decision_timing 1件。WASI の除外も decision_timing |
| アプリ | 型検査、CLI 32、Web 89、Edge 644、Warehouse 82、契約定義9件合格。通常除外の実接続7件は両環境の契約で、Edge の live 1件はローカル Wrangler で別途合格。Edge の本番用・任意大規模試験は除外 |
| 段階3・接続 | Node 101件、CI 定義9件、物理移送 Python 5件、行列比較 Python 17件、Python クライアント68件、独立 ADBC Rust 11件・Python 22件、Flight SQL Go 16件・Python 9件、BI 関連10＋2＋3件合格。Go vet 合格 |
| 実接続 | 3C 接続比較は Native 14、Workers 12項目。3D 業務シナリオは各5項目。実 IdP や本番外部サービスによる検証は含まない |
| 3B | チェックポイント1,000・5,000・20,000件、両環境の管理データ復元、物理移送と再読込、Iceberg 復元15件、観測判定の合成予行74件合格。予行は本番観測に算入しない |
| 共通契約 | Native と Workers で通常542・OIDC 19・管理者19手順の結果一致。ブラウザー、停止復旧、Stream、Task、Resource Monitor、ローカル AI、AI SQL、アシスタント、ML、ルーチン、複製、MERGE、メタデータ、GC、ステージ、取り込み、COPY を確認 |
| 配布 | Native Compose 新規導入と旧イメージからの更新で、OIDC・SQL・権限・監査・復元・上書きと破損拒否が合格。Cloudflare は Wrangler のドライラン、ローカル移行・復元検査が合格 |
