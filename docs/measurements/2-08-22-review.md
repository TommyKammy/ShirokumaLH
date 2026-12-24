# 2-08・2-09・2-20〜2-22 の独立再レビュー

2026-12-24。対象は [段階 2 の計画](../plans/stage-2.md) のうち、VARIANT、テーブル保守、ADR-0002 とコア型、AI ガバナンス、AI SQL の 5 タスク。2-08 は PR #118 を含む。変更前の作業ツリーを別途保存し、OpenCode が実装した差分を Codex が再確認した。送信先はループバックの模擬 HTTP サーバーで、合成値だけを使用した。

## 課金と拒否の再現

ネイティブの HTTP SQL で、1 回の予約を 70 マイクロ米ドル、日次予算を 140 マイクロ米ドルとした。正しい形式の回答と、入出力がともに 0、合計が 5,000 という矛盾する usage を返した。

| 試験 | 修正前 | 修正後 |
|---|---|---|
| R-01。ERROR、次に NULL モードで各 1 回実行 | ともに成功し、0 で精算 | ともに RESOURCE_LIMIT_EXCEEDED。履歴は SETTLEMENT_PENDING、各 70 を保持。利用量の検証失敗と表示 |
| 同じ日にもう 1 回実行 | 3 回目も送信し成功 | 予算超過で REJECTED。送信は計 2 回 |
| R-02。既定モデルは SUMMARIZE のみで AI_SENTIMENT を実行 | AI_UNAVAILABLE で拒否、AI 利用履歴は空 | 送信せず同じコードで拒否し、REJECTED が 1 件。用途 SENTIMENT、クエリ ID と実行者あり、モデル ID と経路は NULL |

アダプター単体では不正な数値、合計不一致、不完全な usage と正常な合計を検査した。usage 自体を省略した正常応答では、結果を返して予約を保持する。SQL サービスでは複数用途の文で未設定の用途が 2 回現れても重複記録しないこと、設定不正時も SQL 本文を記録しないことを確認した。

## 半構造化データの送信

[R-03 の結合試験](../../apps/edge/test/ai-sql-contract.mjs) は修正前のバイナリで `arg-variant-whole: expected rejection` となった。初回修正後に別の SQL で混合型の COALESCE、CASE、UNION ALL、VALUES、続いて保存ビューを調べたところ、型が未確定になり JSON を暗黙に送信する経路が残っていた。AI 引数の型を推論するときはビューの展開時から半構造化の候補を保持し、送信前に各引数の位置で確認するよう追加修正した。

最終版では両環境で VARIANT、パス、JSON null、OBJECT、ARRAY、複数引数、別名、CTE、混合型、保存ビューとその入れ子の拒否について、各 SQL の前後で模擬サーバーの受信件数が変わらなかった。通常の文字列式、明示変換、マスキング後の文字列は処理できた。ネイティブ版で別途、FLATTEN の VALUE・THIS、スカラー副問い合わせ、0 行の場合も含む 10 文を連続して拒否し、送信 0 件を確認した。続く 2 文では `v:x::VARCHAR` が `world`、`TO_JSON(v)` が `{"x":"world"}` として届いた。

## FLATTEN の入力と推定量

R-04 は `PARSE_JSON(CONCAT('[', RANDOM()::VARCHAR, ',1]'))` を入力にし、要素と展開元を比較した。修正前は同じ入力行でも THIS が展開後の行ごとに変わった。修正後は TABLE 形式と、元表の ID も含めた LATERAL 形式で、同じ入力行からの THIS が一定で VALUE と該当要素が一致した。

R-06 は 0 を 5,800 個並べた 11,601 バイトの配列を 1 行だけ用意した。LATERAL 形式で同じ新規エンジンに対し、最初に `COUNT(*), SUM(LENGTH(f.value))`、続いて `COUNT(*), SUM(LENGTH(f.this))` を問い合わせた。修正前の後者は 67,285,800 バイト相当で成功し、THIS だけで上限 67,108,864 バイトを超えていた。TABLE 形式でも再現した。

| ローカルのネイティブ版 | 開始時 RSS | 観測最大 RSS | 結果 |
|---|---:|---:|---|
| 修正前、比較用に VALUE だけ実行 | 62,048 KiB | 79,408 KiB | 5,800 行 |
| 修正前、VALUE と THIS を順に実行 | 76,400 KiB | 321,408 KiB | 両方成功 |
| 繰り返し分を加算した後、同じ順で実行 | 62,704 KiB | 80,352 KiB | VALUE は成功、THIS は RESOURCE_LIMIT_EXCEEDED |
| JOIN 条件の検査を追加した後、同じ順で実行 | 62,320 KiB | 94,048 KiB | VALUE は成功、THIS は RESOURCE_LIMIT_EXCEEDED |
| 実表の列を照合する最終版、同じ順で実行 | 62,304 KiB | 80,896 KiB | VALUE は成功、THIS は RESOURCE_LIMIT_EXCEEDED |

デバッグビルドで各試行のプロセスを分け、macOS の `ps -o rss` で約 40 ms 間隔に標本を採った。各条件 1 回の観測であり、厳密なピーク値や性能保証には使わない。64 MiB は 1 入力値あたりの推定展開量の上限であり、エンジン全体の常駐メモリは別に測定した。

最初の上限修正で JOIN の ON だけで THIS を使う場合が漏れていた。最終版では TABLE 形式で `JOIN (SELECT 1 AS k) x ON LENGTH(f.this) > x.k`、WHERE での参照、`f.*` がいずれも上限で拒否された。COUNT(*) と VALUE の集計は 5,800 行で成功した。USING と NATURAL JOIN も [エンジンの回帰試験](../../crates/engine/src/variant.rs) に含めた。

再レビューで NATURAL JOIN の相手が実表だと THIS を常に数える過剰拒否も見つけた。最終版では列定義を照合する。`JOIN_SEQ(SEQ BIGINT)` に 0 を 1 行だけ格納し、上の配列に対して NATURAL JOIN と USING(SEQ) がともに 5,800 行となった。結合先の列が解決できない場合は安全側で見積もる。実表・CTE の THIS の有無をテストした。実表の列別名を付け替えるケースは DataFusion で列解決エラーとなる組み合わせがあり、該当ケースは書き換え結果で上限判定の有無を検査した。

R-05 では VARCHAR の `'null'` と JSON 文字列の VARCHAR 変換は偽、JSON null は真、SQL NULL は NULL。初回修正では型指定のない NULL と、全件が NULL の VALUES 列が偽になったため、スカラーと配列をそれぞれ修正して HTTP SQL でも再確認した。NULLIF、パス、ビュー、FLATTEN の値についても論理型に従う。

### 別件の制約

実表 `JOIN_THIS("THIS" VARCHAR)` の列を `NATURAL JOIN JOIN_THIS j("VALUE")` と直接改名する形は、FLATTEN を使わない対照 SQL でも列解決エラーになった。小さい配列と実表を使った HTTP SQL で `NATURAL JOIN (SELECT "THIS" AS "VALUE" FROM JOIN_THIS) j` は一致した 1 行を返した。この列別名の制約は今回の修正対象に含めていない。

## 再検証

| 項目 | ローカルの結果 |
|---|---|
| `bash scripts/ai-contracts.sh` | Workers・ネイティブ両方で初回 11 件の履歴、再起動後 14 件。予算、拒否、再試行を確認 |
| `SHIROKUMA_GC_PREBUILT=1 bash scripts/ai-sql-contracts.sh` | 最終ビルドで 6 関数、権限取消、行制御、マスキング、異常応答、送信制御、同一文内再利用が両環境で合格 |
| 10 万行の合成入力 | 10 種類の反復は 1 回、すべて異なる場合は 782 回。Workers 版で 838 ms と 4,657 ms、ネイティブ版で 600 ms と 4,258 ms。並行して別の試験を実行中の参考値 |
| `pnpm typecheck`、`pnpm test` | 型検査合格、518 件合格、10 件スキップ、1 件 TODO。スキップのうち契約試験 7 件は両環境で別途実行 |
| `SHIROKUMA_BROWSER_TEST=1 SHIROKUMA_GC_PREBUILT=1 bash scripts/contracts.sh` | 同梱 Chromium がないため CHROME_PATH にローカルの Google Chrome を指定して再実行。ブラウザー・CLI 各環境 22 件、通常 542、OIDC 19、管理 19 ステップ一致。再起動時の復旧、MCP、Stream、Task、Resource Monitor も合格 |
| Wasm | core、application、contracts、sql の wasm32-wasip1 試験 344 件合格、1 件 ignored |
| `cargo test --offline --workspace` | 691 件合格、7 件 ignored。ドキュメントテストまで終了コード 0。実表の NATURAL JOIN に対する最後の過剰拒否修正を入れる前にビルドを開始したため、全体試験中のエンジンライブラリは 93 件 |
| 最終差分の静的検査と対象試験 | `cargo fmt --all -- --check`、ワークスペース全ターゲットの Clippy（警告をエラー扱い）、エンジンのライブラリ 94 件と VARIANT 結合 2 件が合格。macOS のデバッグリンク時に既存の `__eh_frame` サイズ警告あり |
| `SHIROKUMA_GC_PREBUILT=1 bash scripts/gc-contracts.sh` | 両環境で期限切れ、ファイル回収、WAP、テーブル保守に合格。保守前の CLONE、過去版、Stream を照合 |
| `LH_TEST=copy bash scripts/stage-contracts.sh` | 両環境で JSON COPY、精度、FLATTEN、マスキング、行制御、CTAS、ビュー、Stream、権限変更と再送を確認 |

全体試験と通常の契約試験は、実表の NATURAL JOIN の最終修正と並行して実施した。修正後のエンジン 94 件、VARIANT 結合 2 件、AI SQL・テーブル保守・COPY の両環境での契約試験、HTTP SQL の実表照合は別途行い、全体の件数には加えていない。

## 再判定

R-01〜R-05 は修正済み。R-06 は推定量とメモリの測定から修正が必要と判断し、追加修正と回帰確認まで完了した。

| タスク | 判定 | 判定根拠 |
|---|---|---|
| [2-08 VARIANT](2-08-variant.md) | ローカル合格 | 関数・JSON 取り込みとマスキングを両環境で再確認。R-04〜R-06 と AI との境界を追加確認 |
| [2-09 テーブルの拡充](2-09-table-maintenance.md) | ローカル合格 | CLUSTER BY・COMPACT 後の過去版、複製、障害復旧。見送り項目の判断に変更なし |
| [2-20 ADR-0002 と仕様書](2-20-ai-ml.md) | 完了 | ADR は accepted。コアの型、権限、可視性と SQL の分類を再確認 |
| [2-21 AI アダプターとガバナンス](2-21-ai-governance.md) | ローカル 4 項目合格、本番保留 | 通常操作、範囲、監査、予算。R-01・R-02 と再起動を確認。依頼者指定により Workers AI の実環境での遅延・Neuron 使用量・費用は未測定 |
| [2-22 AI の SQL 関数](2-22-ai-sql.md) | ローカル 3 項目合格 | マスク前の値と非表示行の送信なし。10 万行のバッチ数は上限内。R-01〜R-03 を再確認 |

実モデルの品質評価と本番の外部送信は行っていない。今回の判定は 5 タスクを対象とし、段階 2 全体の出口判定は含めない。
