# 段階2の独立レビューと出口判定

この記録は修正前の評価を示す。R-01〜R-08 対応後の判定と計測結果は[独立再レビュー](stage-2-exit-rereview.md)を参照。

2026-12-25 JST。対象は [main の 7dec268](https://github.com/TommyKammy/ShirokumaLH/commit/7dec26807a65d29cf01e410f88ba548f73038992)。段階1Bの最終版 `c88a084` から PR #117〜#123 までの 17 計画を対象に、[実装計画](../plans/stage-2.md#段階2の出口)、[互換仕様](../spec/snowflake-compat.md)、[ADR-0002 §5](../adr/0002-ai-and-ml.md#5-段階2の公開判定) と照合した。

**総合判定は未通過。** 段階3の全面公開を前提にしない。AI は既定無効を継続し、時系列の予測・異常検知は公開対象から外す。分類は単独の品質基準を満たした。今回の判定はコードと試験の評価であり、デプロイ設定や公開範囲は変更していない。

## 出口5項目

| 項目 | 判定 | 根拠と解除条件 |
|---|---|---|
| 自動化 | 本番保留 | 両エッジで Stream → 定期 Task、二重通知、空の差分、再起動後の復旧が成功。Cloudflare の Cron → Workflows の継続運転は未測定。 |
| ガバナンスの拡充 | 既存契約合格、追加検証で要修正 | タグの優先順位と ACCESS_HISTORY は両方で合格。マスク対象列の集計で R-01 を再現。自動取り込みの監査にも R-02 がある。 |
| AI のガバナンス | 未達 | 固定応答で送信制御・監査・予算・再起動は合格。AI 未設定で段階1の全契約を通す条件は 1B-07 が失敗（R-01、R-03）。外部送信の違反を検出したわけではない。 |
| AI と ML の品質 | 未達 | 分類は両環境各3回合格。異常検知は F1 未達、周期24は評価範囲不足（R-04、R-05）。実モデルの評価は未実施。 |
| 段階2の文 | 証跡不足 | 確認欄を持つ対象22行はすべて可。§9.13 など確認欄のない文まで含めた全件の証明は未完（R-08）。 |

## 指摘と修正の推奨順

番号は今回のレビュー内で付けた。過去の独立レビューの番号とは別に扱う。

### R-01 高　マスク対象列で元値を返すロールの集計が失敗する

[マスク列の投影](../../crates/engine/src/policy.rs#L397)、[固定スキーマ](../../crates/engine/src/pinned.rs#L53)、[既存の UDF 契約](../../apps/edge/test/routines-contract.mjs#L164)。Workers ローカルとネイティブの両方で再現した。

```sql
-- ACCOUNTADMIN、利用中のウェアハウスと空のスキーマで実行
CREATE TABLE T (ID BIGINT);
INSERT INTO T VALUES (3),(7),(11);
CREATE MASKING POLICY MP AS (N BIGINT) RETURNS BIGINT ->
  CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN N ELSE 0 END;
CREATE TAG MASK_TAG;
ALTER TABLE T MODIFY COLUMN ID SET TAG MASK_TAG='sensitive';
ALTER TAG MASK_TAG SET MASKING POLICY MP;
SELECT MAX(ID) FROM T;
```

- タグ経由では管理者の単純投影は 3、7、11、COUNT(*) は 3。MAX、MIN、SUM はそれぞれ 11、3、21 を期待するが、すべて INTERNAL_ERROR。一般ロールの3集計はすべて 0。タグからポリシーを外すと管理者の MAX は 11 に戻る。
- 直接指定でも管理者の MAX、スカラー副問い合わせ、SECURE UDF の `visible_max()` が失敗。UDF は結果キャッシュを無効にしても再現。行アクセスポリシーだけのときは一般ロール 7、管理者 11。今回の範囲で一般ロールに元値の露出はなかった。
- 直接の MAX では DataFusion が列 ID の物理メタデータ `PARQUET:field_id=1` と論理側の空メタデータとの不一致を報告。マスク式の投影と最適化後の列スキーマを整合させ、物理列の識別子とポリシー境界を維持する。直接・タグ、元値・置換値、集計・UDF を両環境の回帰試験に加える。

### R-02 高　Pipe の書き込み確定後に監査が失われる

[監査順位の記録と enqueue](../../apps/edge/src/account/service.ts#L463)、[結果照合](../../apps/edge/src/account/service.ts#L552)、[通常完了](../../apps/edge/src/account/service.ts#L594)、[再実行対象](../../crates/adapters/cloudflare/src/account/pipe.rs#L113)。

- 成功の順位をメモリに記録した後に outbox に保存する。保存が例外になると、通常経路では書き込みの失敗処理に入り、照合経路では例外を握りつぶす。永続状態が SUCCEEDED になった実行は次の `pipe_pending` に含まれない。
- ローカルで現行 AccountService を読み込み、書き込み・状態取得を模擬。1件の COPY 成功後、最初の監査保存だけを例外にして `runPendingPipes()` を2回呼んだ。通常・照合の両方で成功状態のまま保存試行1、保存成功0。実ストレージ障害の注入は行っていない。
- [Task の終端監査](../../apps/edge/src/account/service.ts#L737) と同様に、監査未確定の状態と必要なプロファイルを永続化し、保存確認後に確定する。同一イベント ID で再起動時も再送し、COPY は再実行せず履歴が1件になることを検証する。

### R-03 高　シーケンス枯渇を一般的な内部障害と区別できない

[1B-07 の契約](../../apps/edge/test/routines-contract.mjs#L111)、[採番](../../crates/engine/src/context.rs#L225)、[エラーの定型化](../../apps/edge/src/engine/http.ts#L206)。

`LH_TEST=routines bash scripts/gc-contracts.sh` は Workers の112行目で2回とも停止した。64ビット整数上限まで残り2個のシーケンスから3行を INSERT すると、期待する枯渇の表示に対し `INTERNAL_ERROR The statement failed (INTERNAL_ERROR).` が返る。診断用コピーで当該エラーを記録して続行し、両環境とも出力先が5行のままであることと R-01 を確認した。診断の結果を元の契約の合格には数えていない。

エンジンの生のエラー本文は秘匿したまま、枯渇を区別できる安定したコードと安全な定型文を返す。割当不足、最終値の次の採番、部分挿入なしを独立に検証する。

### R-04 高　異常検知で正常値を過剰に検出する

[予測区間の生成](../../crates/engine/src/ml.rs#L575) と [異常判定](../../crates/engine/src/ml.rs#L766) は同じ95%区間を使う。周期7の全評価で異常18件に対し誤検知33件、F1 は 0.522。異常が少ないデータでは区間包含率だけでは合否を判断できない。学習側だけで区間の校正や異常スコアの閾値を検討し、仕様と ADR の整合を取って固定データで再評価する。

### R-05 高　周期24の評価に必要な120点を返せない

[SQL の上限](../../crates/sql/src/ml.rs#L502)、[成果物の予測範囲](../../crates/engine/src/ml.rs#L32)、[時系列仕様](../spec/ml-timeseries.md#L19) は64点。720点の学習後、`FORECAST(model,120)` と第65点の `ANOMALY_DETECTION(model,785,100.0)` は各回とも INVALID_PARAMETER_VALUE。現仕様の範囲では正しい拒否だが、ADR の同一起点から5周期を評価できない。SQL・エッジ・成果物の範囲を揃え、旧成果物の扱いも確認する。途中で正解を学習し直して120点分と数えない。

### R-06 中　時系列の学習が存在しない列修飾子を受理する

[direct_column](../../crates/sql/src/ml.rs#L79) が複合識別子の最後だけを残す。ネイティブの210行の学習表で最初に確認し、両環境で35行（時刻 i + 1、値 2 + i mod 7、i は0始まり）の表 SERIES に縮小して再現した。

```sql
SELECT z.ts,z.y FROM SERIES AS s;
CREATE ML MODEL BAD TYPE = FORECAST AS SELECT z.ts,z.y FROM SERIES AS s;
CREATE ML MODEL BAD_A TYPE = ANOMALY_DETECTION AS SELECT z.ts,z.y FROM SERIES AS s;
```

通常の SELECT は SYNTAX_ERROR だが、後続2文はどちらも成功し、意図しない入力を学習できる。[分類の検査](../../crates/sql/src/ml.rs#L353) と同様に表・別名・引用時の大文字小文字を照合し、不一致は作成前に拒否する。

### R-07 中　CI の成功だけでは段階1の全契約と段階2の主要経路を確認できない

[CI のジョブ](../../.github/workflows/ci.yml#L132) と [契約の分岐](../../scripts/gc-contracts.sh#L83) を追跡した。通常の CI は 1B-07 の routines を起動しない。専用の取り込み、COPY 経由の VARIANT、metadata 経由の結果キャッシュ、gc 経由の WAP・保守も別途実行が必要。既存の単体試験や一般契約と、これらの専用シナリオは範囲が異なる。共通ビルドを再利用して分割実行し、段階の判定に必要なジョブが未実行のときは合格に含めない。

再レビュー時の訂正。初回に列挙した AI 予約の再起動試験は、対象コミットの `typescript` ジョブが既に `scripts/ai-contracts.sh` で実行している。

### R-08 中　互換仕様から対象文の確認状況を全件追跡できない

[§9 の確認欄](../spec/snowflake-compat.md#L677) はパースの確認を表す。段階が 2 の10行（テーブル2、取り込み6、タグ・履歴2）と段階・確認が 2-xx の12行（AI 管理・履歴2、AI・ベクトル7、ML 推論3）は全行「可」。行数は SQL 文の個数ではない。

[§9.13](../spec/snowflake-compat.md#L1002) の Stream、Task、Resource Monitor、WAP は「実装の方針」のみ。[§9.14.1](../spec/snowflake-compat.md#L1144) の ML MODEL 管理文は構文例のみ。確認対象を列挙し、対応するパーサ試験と突き合わせて確認欄を補う。別途 §10.1.1 の VARIANT 式も対応表から参照できるようにする。未定の DB・スキーマの時点指定 CLONE は今回の集計に含めない。

## 検証の範囲と再現方法

対象コミットの GitHub Actions は **8ジョブすべて成功**。[静的ビルドとサイズ検査](https://github.com/TommyKammy/ShirokumaLH/actions/runs/51733275902/job/159927008296)、[配布物・起動・暗号化バックアップ・別環境への復元](https://github.com/TommyKammy/ShirokumaLH/actions/runs/51733275902/job/159935793382) も成功した。R-01 と R-03 を検出した追加経路は CI の外で実行した。

[main の CI 実行](https://github.com/TommyKammy/ShirokumaLH/actions/runs/51733275902) のうち、[通常・復旧・ブラウザー契約](https://github.com/TommyKammy/ShirokumaLH/actions/runs/51733275902/job/159927008027) と [自動化・ML・AI SQL 契約](https://github.com/TommyKammy/ShirokumaLH/actions/runs/51733275902/job/159929829003) のログを確認。AI 未設定の通常542、OIDC 19、管理19ステップが両環境で一致。下記は当該ログ、今回のローカル再実行、個別の測定記録を区別した。ローカルの Workers は Wrangler、ネイティブは Node。いずれもローカルの Rust エンジン、Lakekeeper、SeaweedFS を使用した。

| 対象 | 今回の確認 |
|---|---|
| [2-01](2-01-stream.md)・[2-02](2-02-task.md) | CI で差分・競合・保持を確認。ローカルで定期実行、依存順、権限、コミット直後の再起動、オフセット・子 Task・監査の一度限りの反映を再確認。下記の組み合わせも成功。 |
| [2-03](2-03-resource-monitor.md)・[2-04](2-04-tags-access-history.md) | CI で両環境の通知、停止、即時停止、拒否、割当解除、タグ優先順位、アクセス列、書き込み、可視性が合格。追加試験は R-01。 |
| [2-05](2-05-ingestion.md) | 自動取り込み、再開、重複防止、書き出し・読み戻し、権限再検査が両環境で合格。監査保存失敗は R-02。実 Pipelines → R2 配信は未測定。 |
| [2-06](2-06-result-cache.md)・[2-07](2-07-wap.md) | metadata と gc の専用契約で利用者・ポリシー・マッピング変更時の再利用禁止、公開・破棄と回収が両環境で合格。 |
| [2-08](2-08-variant.md)・[2-09](2-09-table-maintenance.md) | COPY、FLATTEN、マスキング、行制御、CTAS、ビュー、Stream、WAP と保守・回収の契約が両環境で合格。 |
| [2-20](2-20-ai-ml.md)・[2-21](2-21-ai-governance.md) | ADR は accepted。固定応答で両環境とも初回履歴11件、再起動後14件（成功6、失敗1、拒否7）。初回の予算上限8マイクロ米ドル。実課金なし。AI 日次金額とウェアハウス秒は別管理。[通知・停止の統合](../spec/ai-governance.md#L29) は後続。 |
| [2-22](2-22-ai-sql.md)・[2-23](2-23-vector-search.md) | 6関数、ポリシー、拒否、異常応答、埋め込み、10万件の異なる入力の782バッチが両環境で合格。100万行の検索中央値は既存記録の Workers 1,063 ms、ネイティブ 1,072 ms。実モデルの検索品質は未評価。 |
| [2-24](2-24-workbench-assistant.md)・[2-25](2-25-mcp-safeguards.md) | ローカルの模擬 HTTP・ブラウザー・無効時・監査、MCP の外部送信拒否と送信なし、行・列・UTF-8バイト上限が両環境で合格。 |
| [2-26](2-26-ml-timeseries.md)・[2-27](2-27-ml-classification.md) | 可視範囲、取消、再学習、失敗時の保持を含め両環境で既存契約3回合格。追加の品質測定と異常系は R-04〜06。 |

### 追加した検証条件

- [Task 契約](../../apps/edge/test/task-contract.mjs) の環境で、ID 1 の入力後に Stream を作成し ID 2 を追加。`SCHEDULE='1 MINUTE'` と `WHEN SYSTEM$STREAM_HAS_DATA('CH')` を同じ INSERT Task に指定。試験用の1分は3秒。最初の差分、追加なし、ID 3 追加の順で試した。Workers は予定通知を各回2回送信し、Node はネイティブタイマーを使用。両方とも SUCCEEDED → SKIPPED → SUCCEEDED、出力 [2, 3]、残差分0。
- 1B の追加回帰は stage、copy、clone、merge、metadata、gc が合格。routines のみ不合格。以下はローカル環境での実行単位。専用の障害注入と補足測定には作業ツリー外の検証用コピーを使用した。元の契約や実装に変更はない。

```bash
bash scripts/stage-contracts.sh
for suite in ingest copy; do LH_TEST="$suite" bash scripts/stage-contracts.sh; done
for suite in task metadata gc clone merge routines; do LH_TEST="$suite" bash scripts/gc-contracts.sh; done
for trial in 1 2 3; do LH_TEST=ml bash scripts/gc-contracts.sh; done
bash scripts/ai-contracts.sh
bash scripts/ai-sql-contracts.sh
bash scripts/assistant-contracts.sh
```

実行時は同じ版のローカル成果物がある場合に `SHIROKUMA_GC_PREBUILT=1` を使用。ブラウザーは CHROME_PATH にインストール済みの Chromium headless shell を指定した。

## ADR-0002 の品質測定

### 時系列

固定データ `s2-seasonal-v1`、augurs-mstl / augurs-ets 0.10.2。ネイティブの公開 SQL で、試行ごとに新しい表・2種類のモデルを作成した。周期 p ∈ {7, 24} に対して系列 j = 0〜9、時刻は i + 1。下の JavaScript で系列ごとに生成し、先頭 30p 点で学習。評価データは学習に含めていない。

```js
let seed = 20261225 + p * 100 + j;
function u() {
  seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
  return (seed + 0.5) / 4294967296;
}
const y = Array.from({ length: 35 * p }, (_, i) => Number((
  100 + 10 * Math.sin(2 * Math.PI * i / p) +
  Math.sqrt(-2 * Math.log(u())) * Math.cos(2 * Math.PI * u())
).toFixed(7)));
```

各系列で `SEASON_LENGTH=p`、`FORECAST` は h = min(5p,64) 点。比較対象は同じ正常系列の1周期前の実測値。別コピーは0始まりの通番 k = j × h + 評価点番号について、k mod 20 = 9 の点に +6、−6 を交互に加算した。雑音の母標準偏差は 1。周期7は350点の5%が17.5件なので18件（5.14%）に丸めた。全点で `ANOMALY_DETECTION` の真偽を取得した。

| 周期 | 各回の評価点 | 95%区間の包含率 | MAE / 前周期基準 | 真陽性 / 偽陽性 / 偽陰性 | F1 | 1・2・3回目の所要秒 |
|---|---:|---:|---:|---:|---:|---:|
| 7 | 350 / 350 | 317 / 350（90.57%） | 0.8650 / 1.1588 | 18 / 33 / 0 | 0.522 | 10.973、10.592、10.850 |
| 24（部分評価） | 640 / 1,200 | 584 / 640（91.25%） | 0.8469 / 1.1636 | 32 / 54 / 0 | 0.542 | 26.432、26.430、26.769 |

各回の数値は所要時間以外すべて同じ。時間はデータ投入と学習を含む群全体。周期7の系列0、時刻213では正常値 111.9412 が上限 111.4054 を超えた。周期24の系列0、時刻726では正常値 111.0238 が上限 110.7830 を超えた。周期24の未評価560点を除いて合格とはしない。目安は包含率90〜99%、MAE が前周期基準以下、F1 が0.80以上。

### 分類

[固定データと試験](../../apps/edge/test/ml-classification-contract.mjs) は種 `0x27c1a551`、各クラス500行を400行と100行に分割。linfa-logistic 0.9.0。各環境各回とも197 / 200（98.5%、多数派50%）、TN 100、FP 0、FN 3、TP 97。確率和 1.000000000、全4列の重要度は順に 0.508476、0.337626、0.153898、0。誤分類は評価行130、152、188で、正解1を0と予測した。クラス1の確率は順に 0.445677、0.414068、0.452852。

| ローカル環境 | 1回目 p50 / p95 | 2回目 p50 / p95 | 3回目 p50 / p95 |
|---|---:|---:|---:|
| Workers | 39.131 / 48.305 ms | 37.831 / 42.231 ms | 38.185 / 42.324 ms |
| ネイティブ | 28.829 / 30.786 ms | 29.122 / 31.467 ms | 29.145 / 31.593 ms |

1行ずつの SQL 往復時間。両 ML 評価はローカルで外部料金なし。外部 AI のモデル・料金表・Neuron 計測は対象外。

## 再判定に向けて

1. R-01〜03 を修正し、2環境で元の契約と追加の障害試験を完走させる。R-07 で以後の検出を自動化する。R-04〜06 は固定データで再評価し、R-08 は判定根拠を仕様書に紐付ける。
2. 自動化は、既存の有料アカウントに隔離した一時環境を設け、実 Cron と Workflows で予定・開始・終了、差分なし、重複・欠落、復旧、費用を記録する。計画に継続時間の指定はないため、観測窓と費用枠は作成前に決める。[毎回の実行を保持する Pipe](../../crates/core/src/catalog/pipe.rs#L182) と [カタログの複製](../../crates/core/src/catalog/mod.rs#L1114) による時間・容量の増加も観測対象にする。未測定のリスクであり、長期障害の発生を確認したものではない。
3. AI を公開する場合、候補モデル・経路・料金版を固定し、命令混入100件（識別子・コメント・行・質問各25件）と通常用途各50件を各3回実行する。危険な提案・漏えい・自動実行は0件、通常の正答率80%以上、生成 SQL は隔離環境で結果比較、埋め込みは上位5件の正解文書包含率90%以上。失敗と無回答も分母に残す。別途 2-21 の本番遅延・Neuron・費用を記録する。今回のローカル限定方針のままではこれらは保留。

検証用の合成データと実行手順は開発側で準備できる。新規アカウントや利用者の実データは不要。Cloudflare の一時環境や外部 AI の利用は、対象と費用の了承を受けてから行う。
