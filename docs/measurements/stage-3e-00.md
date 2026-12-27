# 3E-00　公開候補の準備記録

2026-12-27 JST ｜ [正式計画](../plans/stage-3e.md) ｜ [総合出口判定](stage-3-exit.md)

**着手済み・判定保留。** 配布物生成、対象別回帰、停止判定の合成予行まで実施。RC1 未確定。3E-01 の開始、本番接続、課金、公開は行っていない。

## ソースと試作版

- 基準は `fed94942058c20b168ebb2f2846a03d46d6d9950`。実装基準 `1dbd748` との差は段階3計画と総合出口判定の2ファイル。旧受入版のアーカイブと証跡は保持する。
- 変更前は `0.0.0-stage3d.fed94942058c.53acba438ea1`（[照合値](stage-3e-00-local/baseline.sha256)）。今回の文書を含む試作版は `0.0.0-stage3d.fed94942058c.bf54b4d3c177`（[照合値](stage-3e-00-local/preview.sha256)）。版名は既存生成器の出力。後者は `source.dirty=true` かつ `local-only-not-released`。コミット確定後は新しい版で再検証する。
- Cloudflare・ネイティブとも各777ファイル。変更前との差は README、導入ガイド、保持・PAT制約、段階3・3E・4計画の文書6件のみ。両環境で各62件の Markdown 検査に合格。格納された README と導入ガイドから[保持期間表](../ops/stage3e-data-and-pat.md)を参照できることを確認。
- [生成手順](../ops/stage3d-package.md)の `build --env all` と `verify` を空の出力先2か所で実行。両方で `shasum -a 256 -c SHA256SUMS` が全件成功し、出力を `diff -qr` で比較して差分0。アーカイブはリポジトリ外に一時生成。3E-00 の記録は配布対象外。

## ローカル試験

macOS、Node.js 26.13.0、Rust 1.97.1、既存のローカル Python 試験環境。合成入力・ローカル HTTP・模擬基盤を使用した。機能コードに変更なし。下表は今回実行した範囲で、全体回帰の代替にはしない。

| 対象 | コマンドまたは試験ファイル | 結果 |
|---|---|---|
| 数値型・エンジン | `cargo test --offline --locked -p shirokuma-engine --lib` | 187件成功。Decimal 桁数・分岐順を含む |
| Python | `PYTHONPATH=clients/python python -m pytest -q clients/python/tests` | 75件成功 |
| BI | `PYTHONPATH=clients/bi python clients/bi/tests/test_dialect.py`（BI 環境） | 13件成功。実クライアントとローカル HTTP を含む |
| ADBC | clients/adbc で `cargo test --locked --offline`、`cargo build --locked --offline` 後に LH_ADBC_LIB をその debug ライブラリに設定し `python -m pytest tests/test_adbc_driver.py -q` | Rust 11件、Python 28件成功 |
| PAT・監査・GC | apps/edge の Vitest で pat、pat-do、audit-store、gc の各 .test.ts | 29件成功。参照中・未決着の保護を含む |
| 停止・費用制御 | 同じく warehouse-cost、warehouse-reconcile、limits | 39件成功。仮想時計・模擬実体による照合 |
| 段階3スクリプト | SHIROKUMA_TEST_PYTHON に試験用 Python を指定して `node scripts/ci-stage3-run.mjs node unit --min-tests 99` | 10ファイル99件成功、skip 0 |
| CI 判定ロジック | `node --test scripts/ci-stage3-ci.test.mjs` | 9件成功、skip 0 |

合計490件成功。別に `node scripts/stage3b-observe.mjs rehearse --out <一時ファイル>` の合成74ケースで期待判定と一致（失敗検知を含む）。実測ではなく、独立停止経路や撤去の実操作を証明しない。

## RC1 確定までに残る作業

- [ ] 配布元コミット確定後、クリーンな同一版から再生成・比較し、両環境の版とハッシュを固定する。
- [ ] 固定版の全体回帰、隔離スタック統合、展開した配布物からの導入・更新・復元・撤去、重大変更の独立再確認を完了する。
- [ ] 合成識別子を用いた旧版・CLONE・ステージ・復元後の残存確認を行い、確認できない保存先も記載する。GC 単体試験だけで完全消去を判定しない。
- [ ] 独立停止と撤去を手順に沿って予行し、担当者が下記の確認票で本番移行の可否を判断する。

## 3E-01 開始前の合意票

| 確認事項 | 現在値・合意する内容 |
|---|---|
| 版・対象 | 未確定。固定した両配布物、既存アカウントの隔離先、合成データのみ。識別子は非公開の運用記録へ |
| 時間 | 初回24時間案。JST 9時台・23時台を含む開始・終了日時と延長条件は未合意。合意枠内でも最長72時間 |
| 費用 | 観測分の追加 USD 3 未満は目標。残枠・停止金額・稼働秒数・通知間隔は未確認。SF10 と再配備は別枠 |
| 担当 | 実施者、独立停止担当、別の復元運用者、費用・撤去の確認者はいずれも未指定 |
| 異常時 | 追跡不能・超過見込み・隔離逸脱・想定外起動や重複で投入と定期処理を止める。独立停止経路と連絡方法は要確認 |
| 撤去 | [観測手順](../ops/stage3b-observation.md)に沿い稼働・有効リース0、隔離先と復元先の残存資源、失効、請求を照合。対象一覧と担当者の承認は未取得 |
| 開始判断 | 未合意。空欄や未確定事項を既定値で補って開始しない |
