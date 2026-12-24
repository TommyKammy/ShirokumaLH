# 2-23 ベクトルと類似検索のローカル検証

**判定　[段階 2 の計画](../plans/stage-2.md) にある 3 項目に Workers 版とネイティブ版で合格。**

2026-12-24、`3b774c6` に [2-23 の仕様](../spec/vector-search.md) と実装を加えた作業ツリーで実施した。[契約試験](../../apps/edge/test/ai-sql-contract.mjs) は HTTP SQL、Wasm、Rust エンジン、Lakekeeper、SeaweedFS を通す。送信先はループバックの OpenAI 互換モックに限定した。

## 受け入れ結果

| 計画の条件 | 両環境で確認した結果 |
| --- | --- |
| 埋め込みを保存し、類似度の上位を取得 | AI_EMBED で合成テキストを 3 次元に変換。Arrow の FixedSizeList から数値配列を取り出し、別の INSERT で保存。2 列・7 行を再読込して NULL と要素を照合した。余弦類似度の上位 5 件、内積、L2 距離が別計算と一致した。 |
| 100 万件の全件走査 | 下記の 8 次元データで毎回上位 5 件の ID と距離が一致。検索による AI 送信は 0 件。 |
| 次元の異なる演算を拒否 | 3 演算すべてで VECTOR_DIMENSION_MISMATCH。複数行 INSERT の途中に次元違反があっても追加行は 0 件。モデルの次元違反は AI_ROW_ERROR_MODE が NULL でも文全体を拒否。 |

- 制限ロールでは、マスキング後の入力と閲覧可能な行だけを送信した。USAGE を取り消した後の送信は 0 件。空の結果と NULL 入力でも登録済みの次元を維持した。
- 要素の NULL、単精度の範囲外、ゼロベクトルの余弦類似度を拒否した。モデル応答の順不同、重複・欠落した index、不正な要素を検査した。
- 追加の SQL 検証で、異なる次元の 2 列、INSERT SELECT、列追加と既存行の NULL、ビュー内の演算、UPDATE、CTAS を確認した。次元の変更は拒否された。

## 100 万件の全件走査

Apple M3 Ultra、メモリ 512 GiB、Rust 1.97.1 の dev ビルド、Node.js 26.13.0、pnpm 12.23.0。各環境で別の表を作り、同じローカルエンジンに順番に接続した。

ID 0〜999999 を 6 桁の十進数とし、各桁を左から a〜f とする。ベクトルを [a,b,c,d,e,f,a−e,b−f] とし、10 万行ずつ 10 回 INSERT SELECT した。件数と両端の行を確認してから次の SQL を 3 回実行した。時間はクライアントで計測し、HTTP、実行、Arrow 結果の受信と復号を含む。結果キャッシュは無効。ストレージや OS のキャッシュは消去していない。

```sql
ALTER SESSION SET USE_CACHED_RESULT = FALSE;
SELECT id, VECTOR_L2_DISTANCE(embedding, CAST('[4,4,4,4,4,4,0,0]' AS VECTOR(FLOAT,8))) AS distance
FROM VEC_BENCH ORDER BY distance ASC, id ASC LIMIT 5;
```

ビルドと他の検査を終えてから、契約試験を単独で実行した結果を示す。挿入時間は検索時間から除外した。

| 環境 | 100 万行の挿入 | 検索 1 回目 | 2 回目 | 3 回目 | 検索中央値 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Workers ローカル | 24.370 秒 | 1081 ms | 1060 ms | 1063 ms | **1063 ms** |
| ネイティブ | 24.107 秒 | 1086 ms | 1066 ms | 1072 ms | **1072 ms** |

全 ID の距離を JavaScript でも計算した。先頭は ID 444444（距離 0）、続く同距離 1 の 4 件は ID 443444、444344、444544、445444 の順だった。

初回は Rust 検査が並行し、Workers 版で 1152、1141、1156 ms、ネイティブ版で 1106、1136、1149 ms を記録した。

8 次元の合成データで全件走査の正しさと時間を確認した。実モデルでの検索品質（正解文書が上位 5 件に入る割合 90% 以上）は段階 2 の公開判定に残す。Workers AI 本番の遅延、Neuron 使用量、費用は未測定。

## 回帰試験とレビュー

- Rust は SQL・Cloudflare アダプターで 248 件合格、通常実行で除外された復旧試験 1 件は、専用データを使った中断・再開時に両環境で合格。SQL の WASI 版は 155 件合格。エンジンの単体試験と variant・vector_math の結合試験は合計 117 件合格。
- ワークスペースの Clippy（警告をエラーとして検査）、rustfmt、ゼロ依存検査に合格。macOS のデバッグビルドでは例外処理用テーブルの大きさに関するリンカー警告が出た。
- pnpm typecheck に成功。pnpm test は 545 件合格、10 件スキップ、1 件保留。
- AI ガバナンスの契約試験では両環境とも再起動後に履歴 14 件（成功 6、失敗 1、拒否 7）、送信 7 回を確認した。
- AI 無効時の共通契約試験で両環境の通常 542、OIDC 19、管理 19 ステップが一致。pnpm test でスキップする契約試験 7 件も両環境で実行した。ブラウザー・CLI は各 22 項目に合格。
- MCP、書き込みの障害復旧と物理行 ID、Stream、Task の再起動、Resource Monitor の通知・停止・割り当て解除を両環境で確認した。GitHub Actions は今回の検証に含めていない。
- 実装と試験コードは OpenCode に委任し、仕様、差分レビュー、修正指示、再試験と判定は Codex が担当。結合試験で Iceberg の内部行 ID と要素 ID の割り当て、読み込み時のソート順の扱い、Arrow の単精度・倍精度の検査を修正した。通常入力をバッチ形式の JSON と誤認するケースと、不正な応答が混在した場合の次元検査も回帰試験に含めた。

## 再現

開発用依存と deploy/native のローカルサービスを用意し、リポジトリ直下で実行する。通常の AI SQL 契約試験は 100 万件の計測を省略する。今回は Playwright が指定する Chromium が未導入のため、ブラウザー試験では CHROME_PATH に既存の Google Chrome 159 の実行ファイルを指定した。

```sh
LH_VECTOR_BENCH=1 bash scripts/ai-sql-contracts.sh
bash scripts/ai-contracts.sh
pnpm typecheck
pnpm test
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p shirokuma-sql -p shirokuma-adapters-cloudflare
cargo test -p shirokuma-sql --target wasm32-wasip1
cargo test -p shirokuma-engine --lib --test variant --test vector_math
SHIROKUMA_BROWSER_TEST=1 bash scripts/contracts.sh
```
