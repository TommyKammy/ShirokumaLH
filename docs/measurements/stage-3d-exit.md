# 段階3D　ローカル出口判定

[正式計画](../plans/stage-3.md) ｜ [着手・モック受入](stage-3d-start.md) ｜ [追試手順と実画面](stage-3d-local/README.md) ｜ [段階3 総合判定](stage-3-exit.md)

2026-12-26 UTC（12月26〜27日 JST）。対象は dd713b6 の作業ツリーから生成したローカル候補 `0.0.0-stage3d.dd713b67f03c.8502680d4eec`。[SHA-256](stage-3d-local/archives.sha256) で照合する。未コミットの前段の成果も含むため、HEAD だけでは再現できない。

**2026-12-27 JST に 3D のローカル技術判定に合格し、同日に利用者が上記候補のローカル成果を正式受入。** 2026-12-26 JST の Loopo 版モック受入に続き、今回は 3A からの改善2件を含む製品実装とローカル検証結果を受入済み。3D 全体の通過は保留、一般公開は不可。

| 項目 | ローカルで照合したこと |
|---|---|
| 3D-01 運用・診断 | [運用概要](stage-3d-local/trend.png)は直近14日と前14日の可視実行件数を UTC で比較。費用は SHOW LIMITS の利用量と上限を表示し、請求額の推計はしない。[接続と復旧](stage-3d-local/connect.png)はロール・接続先と環境別の復旧先確認手順を表示。復旧環境の自動検出・自動切替はしない。[CLI](stage-3d-local/trace-CLI.png)・[MCP](stage-3d-local/trace-MCP.png) で本人のエラー履歴に到達し、他者の履歴は表示しない |
| 3A 引継ぎ 1 | メール / OIDC × Native / Workers × 4経路の16件。登録名、接続先、クライアント ID、要求・許可範囲、拒否と中止を照合。テスト用 IdP を使用 |
| 3A 引継ぎ 2 | [Task](stage-3d-local/TASK.png) と [Pipe](stage-3d-local/PIPE.png) の複製元・先、権限別表示、再開・次回・成功・再停止、倉庫起動差0。Task は実行履歴と照合。Pipe は新着確認の目安、最後の結果と日別件数を表示。詳細な履歴はクエリ・監査ログで確認 |
| 3D-02 導入 | README、Apache-2.0、[対応表と手順](../ops/stage3d-onboarding.md)、[配布・検証](../ops/stage3d-package.md)、[更新と撤去](../ops/stage3d-update-restore.md)。両配布物の再生成でハッシュ一致。展開先で CLI 検査、Wrangler dry-run 5件（導入ガイド、通常・管理用の各2 Worker）、D1 ローカル移行と認証無効化、Account DO [復元を確認](stage-3d-local/cloudflare.txt)。[Native Compose](stage-3d-local/compose.txt) は空環境と前版更新を分け、双方で OIDC、権限、SQL、監査、再起動、破損・上書き拒否、復元、撤去を確認 |
| 3D-03 シナリオ | [固定サンプル](../../samples/stage3d/README.md)は5行から差分7行を経て6行。権限2系統、Time Travel・CLONE、Stream、再処理、Superset / SQLAlchemy の再取得を[両環境で確認](stage-3d-local/scenario.txt)。[更新](stage-3d-local/upgrade.txt) は各20/20、[実プロセス移送と復元](stage-3d-local/restore.txt) は Native 84/84・Workers 83/83。書き込み再開後の行・ロール・付与の差分を照合して再適用し、重複なし。Lakekeeper の実時間試験は 1,801.26 秒で合格 |
| 3D-04 判定 | [総合判定](stage-3-exit.md) は公開不可。実デプロイ、外部への配布、署名、一般公開なし |

## 独立レビューと修正後の再判定

OpenCode が実装と指摘修正、Codex が基点保存、差分レビュー、別の試験操作と再レビューを担当。[7セッション、18実行の記録](stage-3d-local/review.json)を照合し、全535メッセージ ID が opencode-go/deepseek-v4.1-flash の max と一致。別の人間によるレビューではない。

| 初回の問題・確認点 | 修正・再確認 |
|---|---|
| 旧版では SHOW TASKS が両環境で 501、SHOW PIPES は8列 | SHOW TASKS IN ACCOUNT を追加。パーサーと共有コマンド型に Tasks を追加し、既存 Pipe 列を維持して末尾を拡張。[互換仕様](../spec/snowflake-compat.md)と照合。履歴は同一オブジェクト ID・可視性で限定し、保存形式の変更なし |
| 同意画面のアプリ名取得と既定・明示の接続先、表示項目 | 登録情報と実効リソースを照合。認可コードは許可時のみ。認証情報やコード自体は保存しない |
| 時刻が16桁の数値、比較グラフ未取得、Pipe の時刻が紛らわしい | epoch マイクロ秒を変換。可視履歴から28暦日の実測値を集計。空と取得不能を区別。新着がない Pipe の確認時刻を説明。[幅別・実操作の再試験](stage-3d-local/README.md) で確認 |
| 旧スクリプトがシンボリックリンク経由で無実行のまま成功 | 復元・接続・更新の直接起動判定を修正。誤引数は終了2、stdin import は副作用なし。両環境の完走行まで確認 |
| 試験 DB 作成失敗時の削除リスク | 作成成功が確定した DB だけ撤去。失敗時の回帰試験と通常撤去を確認 |
| 配布サンプル・リンク不足、Deploy 先が案内文だけ | 配布許可一覧、リンク、静的ガイドを修正。導入ボタンはガイドのみを配備する設計。本体は既存経路で設定・疎通する。ボタン経由の外部動作は未検証 |

## 回帰と制約

- Rust の contracts・core・sql・Cloudflare ingest 合計390件合格。任意の decision_timing 測定1件は除外。別途実時間期限切れ1件合格。
- CLI 32件、Web 88件、Edge 644件、Warehouse 82件、段階3スクリプト90件合格。4アプリの型検査合格。Edge の通常スキップ3件のうちローカル live は個別に実行して合格。本番用と任意の大規模計測は対象外。
- GC の短周期試験で一時的な競合を確認。[初回と再操作の区別](stage-3d-local/README.md#競合の記録)を参照。受付不明の書き込みは自動再送しない。
- 本番観測・本番接続・SF10 性能測定・本番初回導入・役割別の受入は別途合意する。Cloudflare 実アカウントの初回導入・OIDC・監査反映・復元・撤去と、初見の運用者を含む役割別受入は未実施。自動化した Chrome 操作を人間の受入に算入しない。
