# 観測証跡プリフライト・撤去予行（3E-01B B0-07/08）

`tools/observation-evidence/` は、段階3E-01B の B0-07（証跡の事前検査）と B0-08（失効・撤去の予行）をローカル限定で実行するための Node 標準ライブラリのみの CLI・試験・手順です。

- 正本の観測手順: [docs/ops/stage3b-observation.md](../../docs/ops/stage3b-observation.md)
- 事前調査の境界: [docs/measurements/stage-3e-01a.md](../../docs/measurements/stage-3e-01a.md)
- 既存の収集・照合: `scripts/stage3b-observe.mjs` の `collectBundle` / `evaluateBundle` をそのまま再利用する。既存判定を弱める変更はしない。

このツール群は**ネットワーク、Cloudflare、資格情報、環境ファイル、`target/`、実 Docker、deploy には触れない**。読み書きするのは、呼び出し元が指定したローカルのキャプチャ・模擬台帳・模擬一覧ファイルだけである。模擬撤去は JSON 上の資源一覧を書き換えるだけであり、実資源の撤去やクラウド権限分離の証明にはならない。

## 1. 証跡プリフライト（B0-07）

既存 `collectBundle` でキャプチャディレクトリを正規化し、既存 `evaluateBundle` の判定をそのまま含めたうえで、次を追加検査する。

- 必須キャプチャ資料の欠落（`missing_capture:<path>`）
- 朝9時台・夜23時台（JST）の単独・並行8本、計4条件の不足（`missing_p95_condition:*` / `incomplete_p95_conditions`）
- `measured` / `synthetic` の矛盾・混同（合成の実測扱い、実測への合成記載混入、meta と bundle の provenance 衝突）。`--expect` は**照合専用**で、欠落した provenance を補完しない
- 実測の B-2 固定 p95 条件を入力側 `p95.criteria` から独立に強制する。観測窓内の時刻、経路2、負荷0/8、暖機100対、1,000対以上、単独20 ms・並行8本50 ms以下、`formal: true`（false/欠落を拒否）、合成記載と `.invalid` 等の予約ドメインを拒否する
- 実測プローブは `started_at` と `at`（終了）の両方を必須とし、両方が観測窓内、同じJSTの朝9時台または夜23時台かつ同じ日、`started_at <= at` であることを確認する。`probe.provenance` が `synthetic`（measured以外）の場合は拒否し、全プローブの `base` が同一 origin であること、`account` / `gate` などの colo が実在形式（3文字大文字、`unk`/`unknown` 等を拒否）であることも確認する
- `.jsonl` は1行ごとの記録と、複数行に整形された記録を扱う。各記録全体を検査し、未完・不正な JSON も検査不能として同じ固定理由で拒否する。
- 秘密情報らしきキー・値の混入（`secret_contamination`）。専用観測トークン `lho.<13桁>.<43文字>`、`CF-Access-Client-Secret` 等の Access ヘッダー名、Bearer、秘密鍵、各種トークン、URL 認証情報を、文字列・配列・オブジェクトについてファイルとメモリで共通の走査経路で検出する。検出時およびシンボリックリンク検出時は **collect/evaluate を実行する前に** 固定の失敗理由と件数だけを返す。`secret_scan` は `status: "FAIL"`, `reason: "secret_contamination"`, `count` のみで、検出値・項目パス・既存判定の生レポートを出力しない
- 入力のシンボリックリンクは拒否する。入力ディレクトリ内の隠しファイル・未知ファイルも走査対象にする。CLI の JSON パース失敗時も入力抜粋を表示しない
- `skipSecretScan` 相当のスキップ指定は持たず、常に秘密走査を行う
- 既存 `evaluateBundle` の全失敗コードをそのまま保持（不足・矛盾・既存の全条件を拒否）

```bash
# キャプチャディレクトリを検査（meta.json が必要）
node tools/observation-evidence/cli.mjs preflight \
  --input <local-capture-dir> --out <preflight-report.json>

# 正規化済みバンドルを検査
node tools/observation-evidence/cli.mjs preflight \
  --bundle <local-bundle.json> --out <preflight-report.json>

# 実測証跡として必須（synthetic を拒否、measured 以外は失敗）
node tools/observation-evidence/cli.mjs preflight \
  --input <local-capture-dir> --expect measured --require-production \
  --out <preflight-report.json>
```

終了コードは `0`: `PASS` または `REHEARSAL_PASS`、`1`: `FAIL`、`2`: 入力・使い方の誤り。`synthetic` が正しく通った場合は `verdict: "REHEARSAL_PASS"` かつ `production_eligible: false` であり、ローカル予行に限定される。本番証跡にはならない。`PASS` かつ `production_eligible: true` は、既存判定合格・追加検査合格・`evidence: "measured"` がすべてそろった場合だけである。

秘密検出時は `secret_scan` に `status: "FAIL"`, `reason: "secret_contamination"`, `count` のみを書き、失敗の詳細にも検出値や項目を出さない。通常時は既存判定の `observation_report`、チェック一覧、失敗一覧を含む。

## 2. 失効・撤去の予行（B0-08）

専用台帳（観測元 `source` と復元先 `restore` の模擬資源）から決定的な撤去計画を作り、ローカルの模擬一覧へ適用し、再一覧を照合する。手順は次のとおり。

1. `teardown-plan`: 台帳を検証し、資源 ID・種別・環境ごとの撤去/失効計画と digest を出力する。共有資源は計画に含めない。
2. `teardown-apply`: 計画と台帳の一致、模擬一覧の安全条件（台帳外資源なし・ID/種別/環境/名前一致・重複なし・共有資源宣言済み）を全件確認してから、模擬一覧上で専用資源を削除し、専用 `tokens` を失効（`active: false, revoked: true`）する。問題があれば**変更前に `HALTED` で安全停止**し、`--after` を書かない。
3. 再一覧照合: `teardown-apply` が内部で行うほか、`teardown-verify` で残存資源・有効な認証情報・共有資源の消失/変更不能を検査できる。残存があれば `residual_resources`、有効な認証情報が残れば `tokens_not_revoked` で失敗する。`beforeInventory` を指定する場合は比較元の一覧形式・台帳整合・共有資源全件の存在も検証し、比較元に欠落があれば PASS にしない。
4. 冪等性: 同じ計画を撤去後の模擬一覧へ再適用すると、削除・失効は行わず `already_clean: true` で成功し、模擬一覧は変化しない。

台帳は「専用の模擬資源だけ」を `resources` に置く。すべての資源・環境・共有資源に `simulated: true` が必要で、`source` / `restore` は `dedicated: true`、異なる `namespace` を持つ。既存共有資源は `shared_resources` に `shared: true` で宣言し、撤去対象にしない。`resources` に共有資源や `protected: true` は入れられない（模擬一覧側の `protected: true` も拒否する）。両環境に次の12分類をそろえる: `worker`, `workflows`, `d1`, `r2_buckets`, `container_app`, `pipelines`, `tokens`, `durable_objects`, `pipeline_streams`, `pipeline_sinks`, `audit_destinations`, `scheduled_processes`。別名（例: `do` → `durable_objects`）も受け付け、分類の欠落は台帳検証で失敗する。

```json
{
  "schema": "observation-evidence-ledger/v1",
  "label": "synthetic-local",
  "environments": {
    "source": { "dedicated": true, "simulated": true, "namespace": "dedicated-source" },
    "restore": { "dedicated": true, "simulated": true, "namespace": "dedicated-restore" }
  },
  "resources": [
    { "id": "sim-source-worker", "kind": "worker", "environment": "source", "name": "synthetic-worker", "simulated": true }
  ],
  "shared_resources": [
    { "id": "shared-existing-worker", "kind": "worker", "environment": "shared", "name": "existing", "shared": true, "simulated": true }
  ]
}
```

模擬一覧は `observation-evidence-inventory/v1`、`resources` の各項目に `id`, `kind`, `environment`, `name`（台帳と一致する必須値）, `simulated: true` を持たせる。共有資源は `shared: true` を付ける。専用 `tokens` は模擬一覧に必ず存在し、失効の証拠として `revoked: true`（かつ `active` が true でない）を持つ必要がある。全欠落、`active: false` のみ、`revoked: false` のみ、`active: false` と `revoked: false` の矛盾、`active: true` と `revoked: true` の矛盾は失効済みとして扱わず、安全停止または照合失敗になる。台帳にない資源、ID・種別・環境・名前の不一致、名前欠落、重複 ID、未対応の `protected`、共有資源の未宣言・変更・消失も安全停止または照合失敗になる。

```bash
node tools/observation-evidence/cli.mjs teardown-plan \
  --ledger <ledger.json> --out <plan.json>

node tools/observation-evidence/cli.mjs teardown-apply \
  --ledger <ledger.json> --plan <plan.json> \
  --inventory <inventory-before.json> --after <inventory-after.json> \
  --out <result.json>

node tools/observation-evidence/cli.mjs teardown-verify \
  --ledger <ledger.json> --plan <plan.json> \
  --inventory <inventory-after.json> --before <inventory-before.json> \
  --out <verify-result.json>
```

終了コードは `0`: 合格、`1`: 失敗または `HALTED`、`2`: 読み込み・使い方の誤り。

## 3. デモと試験（既存フィクスチャ使用）

既存 `scripts/stage3b-observe.fixtures.mjs` の合成フィクスチャを使って、ローカルのみでデモと回帰試験を実行できる。出力先はローカルの一時領域または指定ディレクトリに限る。

```bash
# 合成フィクスチャの materialize → preflight → 模擬撤去 plan/apply/verify/再実行/安全停止
node tools/observation-evidence/cli.mjs demo --out <local-demo-dir>

# 試験（Node 標準のみ）
node --test tools/observation-evidence/observation-evidence.test.mjs
```

デモは、既存の合成フィクスチャが `REHEARSAL_PASS` / `production_eligible: false` になること、実測形状フィクスチャが合成記載の混入で拒否されること、既存の失敗注入が既存コードで拒否されること、模擬撤去の成功・共有資源保持・認証失効・冪等・台帳外の安全停止を確認する。いずれもローカル模擬であり、本番の証跡や実資源撤去の代わりにはならない。
