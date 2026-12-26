#!/usr/bin/env node
// 3D-02: guided local onboarding for the Cloudflare standard route and the
// native Compose route. The default is a read-only local dry-run. Only an
// explicit `cloudflare --step connectivity --live` performs GET requests, and
// only after validating a non-example HTTPS site configuration. This tool
// never reads secret/environment files and never changes a service.
import {
  existsSync,
  lstatSync,
  readFileSync,
  realpathSync,
  statSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseImagePins, validateStaticGuideTemplate } from "./stage3d-package.mjs";

export const GUIDE_SCHEMA = "shirokumalh-stage3d-guide/v1";
export const LIFECYCLE_SCHEMA = "shirokumalh-stage3d-lifecycle/v1";
export const CONNECTIVITY_SCHEMA = "shirokumalh-stage3d-connectivity/v1";

const SITE_FIELDS = [
  "prefix", "origin", "issuer", "clientId", "adminSubject",
  "databaseId", "streamId", "auditNamespace",
];
const AUDIT_FIELDS = [
  "event_id", "event_type", "route", "query_id", "operation_id", "user_id",
  "user_name", "role_name", "warehouse_id", "warehouse_name", "query_tag",
  "query_text", "execution_status", "error_code", "object_name", "grantee_name",
  "privilege", "profile", "start_time", "end_time", "bytes_scanned",
];

export class GuideUsageError extends Error {}

const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);

function isReservedExampleHost(hostname) {
  const host = String(hostname).toLowerCase();
  return (
    host === "localhost" ||
    host === "example.com" || host.endsWith(".example.com") ||
    host === "example.org" || host.endsWith(".example.org") ||
    host === "example.net" || host.endsWith(".example.net") ||
    host.endsWith(".example") || host.endsWith(".invalid") || host.endsWith(".test")
  );
}

function validUrlField(field, value, errors, warnings) {
  if (typeof value !== "string" || value.trim() === "" || value.trim() !== value) {
    errors.push({ code: "invalid_string", field, message: `${field} は前後空白のない文字列で指定します` });
    return;
  }
  let url;
  try {
    url = new URL(value);
  } catch {
    errors.push({ code: "invalid_url", field, message: `${field} は URL として解釈できません` });
    return;
  }
  if (
    url.protocol !== "https:" || url.username || url.password || url.search || url.hash ||
    (field === "origin" && url.origin !== value)
  ) {
    errors.push({ code: "invalid_url", field, message: `${field} は HTTPS のオリジン（パス・認証情報・クエリなし）である必要があります` });
    return;
  }
  if (isReservedExampleHost(url.hostname)) {
    warnings.push({
      code: "reserved_example_host",
      field,
      message: `${field} は例示用の予約ドメインです。実環境では実在する設定に置き換えてください`,
    });
  }
}

export function validateSiteConfig(config) {
  const errors = [];
  const warnings = [];
  if (!isObject(config)) {
    return { ok: false, errors: [{ code: "invalid_object", field: "config", message: "設定は JSON オブジェクトである必要があります" }], warnings, reservedExampleHost: false };
  }
  const keys = Object.keys(config);
  for (const field of SITE_FIELDS) {
    if (!(field in config)) errors.push({ code: "missing_field", field, message: `${field} がありません` });
  }
  for (const field of keys) {
    if (!SITE_FIELDS.includes(field)) {
      errors.push({ code: "unexpected_field", field, message: "許可されていないフィールドです。秘密は設定ファイルに含めないでください" });
    }
  }
  for (const field of ["prefix", "clientId", "adminSubject", "databaseId", "streamId", "auditNamespace"]) {
    if (field in config) {
      const value = config[field];
      if (typeof value !== "string" || value.trim() === "" || value.trim() !== value) {
        errors.push({ code: "invalid_string", field, message: `${field} は前後空白のない空でない文字列で指定します` });
      } else if (field !== "adminSubject" && value.length > 200) {
        errors.push({ code: "invalid_string", field, message: `${field} が長すぎます` });
      }
    }
  }
  if (typeof config.prefix === "string" && !/^[a-z][a-z0-9-]{1,39}[a-z0-9]$/.test(config.prefix))
    errors.push({ code: "invalid_prefix", field: "prefix", message: "prefix は小文字英数字とハイフンで、先頭は英字・末尾は英数字にします" });
  if (typeof config.databaseId === "string" && !/^[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(config.databaseId))
    errors.push({ code: "invalid_database_id", field: "databaseId", message: "databaseId は小文字16進の UUID です" });
  if (typeof config.streamId === "string" && !/^[a-f0-9]{32}$/.test(config.streamId))
    errors.push({ code: "invalid_stream_id", field: "streamId", message: "streamId は小文字16進32桁です" });
  if (typeof config.auditNamespace === "string" && !/^audit_[a-f0-9]{32}$/.test(config.auditNamespace))
    errors.push({ code: "invalid_audit_namespace", field: "auditNamespace", message: "auditNamespace は audit_ + 小文字16進32桁です" });
  if (typeof config.clientId === "string" && /\s/.test(config.clientId))
    errors.push({ code: "invalid_string", field: "clientId", message: "clientId に空白は使えません" });
  if (typeof config.adminSubject === "string" && /\s/.test(config.adminSubject))
    errors.push({ code: "invalid_string", field: "adminSubject", message: "adminSubject に空白は使えません" });
  if ("origin" in config) validUrlField("origin", config.origin, errors, warnings);
  if ("issuer" in config) validUrlField("issuer", config.issuer, errors, warnings);
  const reservedExampleHost = warnings.some((warning) => warning.code === "reserved_example_host");
  return { ok: errors.length === 0, errors, warnings, reservedExampleHost };
}

function stripJsoncComments(text) {
  return text.replace(/^\s*\/\/.*$/gm, "");
}

export function inspectCloudflareRepo(root) {
  const errors = [];
  const checks = [];
  const need = [
    "deploy/cloudflare/config.mjs",
    "deploy/cloudflare/example.json",
    "deploy/cloudflare/audit.json",
    "deploy/cloudflare/README.md",
    "deploy/cloudflare/template/README.md",
    "deploy/cloudflare/template/wrangler.jsonc",
    "deploy/cloudflare/template/public/index.html",
    "deploy/cloudflare/check.sh",
    "deploy/clear-auth.sql",
    "apps/edge/wrangler.jsonc",
    "apps/warehouse/wrangler.jsonc",
    "docs/adr/0001-platform-and-dependencies.md",
  ];
  for (const rel of need) {
    if (!existsSync(join(root, rel))) errors.push({ code: "missing_repo_file", field: rel, message: `必要なファイルがありません: ${rel}` });
  }
  try {
    const audit = JSON.parse(readFileSync(join(root, "deploy/cloudflare/audit.json"), "utf8"));
    const names = Array.isArray(audit.fields) ? audit.fields.map((field) => field?.name) : [];
    const normalized = [...names].sort();
    const expected = [...AUDIT_FIELDS].sort();
    if (names.length !== 21 || JSON.stringify(normalized) !== JSON.stringify(expected) ||
        audit.fields.some((field) => typeof field?.type !== "string" || field.required !== true)) {
      errors.push({ code: "audit_schema_mismatch", field: "deploy/cloudflare/audit.json", message: "監査ストリームのスキーマが21列の定義と一致しません" });
    } else {
      checks.push("監査ストリームは21列・必須定義");
    }
  } catch {
    errors.push({ code: "invalid_audit_schema", field: "deploy/cloudflare/audit.json", message: "監査スキーマ JSON を読めません" });
  }
  try {
    const edge = JSON.parse(stripJsoncComments(readFileSync(join(root, "apps/edge/wrangler.jsonc"), "utf8")));
    const warehouse = JSON.parse(stripJsoncComments(readFileSync(join(root, "apps/warehouse/wrangler.jsonc"), "utf8")));
    const edgeBindings = (edge.durable_objects?.bindings ?? []).map((binding) => binding.name);
    if (!["ACCOUNT", "WAREHOUSE_GATE", "WARM_POOL", "ENGINE"].every((name) => edgeBindings.includes(name)))
      errors.push({ code: "edge_bindings_mismatch", field: "apps/edge/wrangler.jsonc", message: "エッジの Durable Objects バインディングが不足しています" });
    const containerClasses = (warehouse.containers ?? []).map((container) => container.class_name);
    if (!["Warehouse", "MaintenanceDO"].every((name) => containerClasses.includes(name)))
      errors.push({ code: "warehouse_containers_mismatch", field: "apps/warehouse/wrangler.jsonc", message: "Warehouse/MaintenanceDO の Container 定義が不足しています" });
    const maintenance = (warehouse.containers ?? []).find((container) => container.class_name === "MaintenanceDO");
    if (maintenance?.images?.maintenance?.dockerfile !== "./container/Dockerfile.maintenance")
      errors.push({ code: "maintenance_image_mismatch", field: "apps/warehouse/wrangler.jsonc", message: "MaintenanceDO の管理用イメージ定義が一致しません" });
    const migrations = (warehouse.migrations ?? []).map((migration) => migration.tag);
    if (!migrations.includes("v1") || !migrations.includes("v2"))
      errors.push({ code: "warehouse_migrations_mismatch", field: "apps/warehouse/wrangler.jsonc", message: "Warehouse の v1/v2 移行が不足しています" });
    else checks.push("Warehouse/MaintenanceDO と v1/v2 移行");
  } catch {
    errors.push({ code: "invalid_wrangler_config", field: "wrangler.jsonc", message: "Wrangler 設定を読めません" });
  }
  try {
    const configSource = readFileSync(join(root, "deploy/cloudflare/config.mjs"), "utf8");
    if (!configSource.includes("workers_dev = false") || !configSource.includes("MaintenanceEntrypoint"))
      errors.push({ code: "standard_route_config_mismatch", field: "deploy/cloudflare/config.mjs", message: "既存の標準経路設定（workers_dev 無効・名前付き MaintenanceEntrypoint）を確認できません" });
    else checks.push("標準経路設定は既存の config.mjs を使用");
  } catch {
    // Missing file is reported above.
  }
  try {
    const template = readFileSync(join(root, "deploy/cloudflare/template/README.md"), "utf8");
    if (!template.includes("前提設定") || !template.includes("静的") || !template.includes("費用") ||
        !template.includes("site.json") || !template.includes("D1"))
      errors.push({ code: "deploy_template_prerequisites_missing", field: "deploy/cloudflare/template/README.md", message: "Deploy テンプレートの前提設定が不足しています" });
    else checks.push("Deploy テンプレートは静的ガイドと前提設定を明記");
  } catch {
    // Missing file is reported above.
  }
  try {
    const templateFiles = new Map();
    for (const rel of [
      "deploy/cloudflare/template/wrangler.jsonc",
      "deploy/cloudflare/template/public/index.html",
    ]) {
      const absolute = join(root, rel);
      if (existsSync(absolute)) templateFiles.set(rel, { data: readFileSync(absolute) });
    }
    const templateErrors = validateStaticGuideTemplate(templateFiles);
    if (templateErrors.length > 0)
      errors.push({ code: "deploy_template_invalid", field: "deploy/cloudflare/template", message: templateErrors.join("; ") });
    else checks.push("Deploy テンプレートは独立配備可能な静的ガイド専用");
  } catch {
    // Missing files are reported above.
  }
  return { ok: errors.length === 0, errors, checks };
}

export const CLOUDFLARE_STEPS = ["validate", "oidc", "basin", "pipelines", "stage", "deploy", "connectivity", "teardown"];

function cloudflareStep(step, config, repoChecks) {
  const prefix = config.prefix;
  const origin = config.origin;
  const base = {
    validate: {
      id: "validate",
      title: "設定検証（ローカル）",
      lines: [
        "site.json の必須項目・予約語・HTTPS 制約・リソース識別子を検証しました。",
        "秘密（トークン・パスワード・クライアント秘密）は site.json やコマンドラインに含めません。",
        ...repoChecks.map((check) => "確認済み: " + check),
      ],
      commands: [],
    },
    oidc: {
      id: "oidc",
      title: "OIDC 構成",
      lines: [
        `IdP のクライアントにコールバック URI ${origin}/api/auth/callback/oidc を登録します（このオリジンを維持）。`,
        "OIDC_ISSUER / OIDC_CLIENT_ID / 最初の管理者の検証済み sub を設定します。",
        "機密クライアントの OIDC_CLIENT_SECRET は秘密管理機構または 0600 のリポジトリ外ファイルだけに置き、引数・Git・ログへ書かない。",
        "開発用サインアップと開発用セッションは無効のままにします。",
      ],
      commands: [
        "export OIDC_ISSUER='<IdP の発行者 URL>' OIDC_CLIENT_ID='<クライアント ID>' FIRST_ADMIN_SUBJECT='<検証済み sub>'",
      ],
    },
    basin: {
      id: "basin",
      title: "Basin Catalog と R2 バケット",
      lines: [
        "専用の非公開 R2 バケットを作り、Basin Catalog（旧 R2 Data Catalog）を有効にします。",
        "カタログの自動メンテナンス（compaction・snapshot expiration）は無効にします。共有バケットや既存カタログを流用しません。",
        "SHIROKUMA_CATALOG_URI・SHIROKUMA_WAREHOUSE・SHIROKUMA_CATALOG_TOKEN と任意の SHIROKUMA_S3_* を 0600 のリポジトリ外 JSON に保管します。",
        "カタログトークンはエンジンと制御プレーンだけが持ち、利用者や結果バケットへ渡しません。",
        "詳細: docs/ops/production-06a-basin.md / deploy/cloudflare/README.md",
      ],
      commands: [],
    },
    pipelines: {
      id: "pipelines",
      title: "Pipelines と監査ストリーム",
      lines: [
        `D1 ${prefix}-auth と、非公開の結果用 R2 ${prefix}-results を作ります。結果バケットの query-results/ に1日後の削除規則を設定します。`,
        "Pipelines の構造化ストリームを deploy/cloudflare/audit.json（21列）から作り、Worker のバインドだけを許可します。",
        "Iceberg sink の出力表は21列を定義順に明示し、追加列・型変換を入れません（Basin 側の __ingest_ts 追加は既存の本番観測どおり）。",
        `作成した D1 UUID・ストリーム ID・監査名前空間（audit_ + 32桁16進）を site.json の databaseId / streamId / auditNamespace に記録します（現在の prefix: ${prefix}）。`,
        "監査配送が初回書き込みから履歴へ現れること、新しい書き込みも反映されることを確認します。",
      ],
      commands: [
        "pnpm --dir apps/edge exec wrangler pipelines streams create lh_audit --schema-file ../../deploy/cloudflare/audit.json --http-enabled=false",
        "pnpm --dir apps/edge exec wrangler d1 create <prefix>-auth",
        "pnpm --dir apps/edge exec wrangler r2 bucket create <prefix>-results",
      ],
    },
    stage: {
      id: "stage",
      title: "名前付きステージ構成",
      lines: [
        "STAGE_ENDPOINT / STAGE_REGION / STAGE_BUCKET をエッジの変数に設定します。",
        "STAGE_ACCESS_KEY_ID / STAGE_SECRET_ACCESS_KEY は内部用、STAGE_ENCRYPTION_KEY は署名 URL 用として Worker の秘密（秘密ファイルまたは wrangler secret）だけで渡します。",
        "STAGE_ENCRYPTION_KEY は復元用に別の保護された場所へ保管し、Git・ログ・site.json に置きません。",
        "署名付き URL の接続先には CLI 端末からも到達できることを確認します。",
        "詳細: deploy/cloudflare/README.md の「名前付きステージ」",
      ],
      commands: [],
    },
    deploy: {
      id: "deploy",
      title: "設定生成とデプロイ（ADR-0001 標準経路）",
      lines: [
        "既存の deploy/cloudflare/config.mjs と Wrangler の経路を変更せずに使います（ADR-0001 の標準経路は Cloudflare、ネイティブは第二ターゲット）。",
        "先に配布物を scripts/stage3d-package.mjs verify で検証し、site.json から設定を生成します。秘密は 0600 の別ファイルに置きます。",
        "D1 移行を適用し、Warehouse（MaintenanceDO の v2 移行と管理用イメージを含む）→ Edge の順にデプロイします。",
        "内部の管理用経路を使う場合だけ既存手順どおり SHIROKUMA_GC_INTERNAL=1 を使い、旧外部経路との混在はしません。",
        "この dry-run はコマンドを表示するだけで、デプロイ・移行・秘密の書き込みを実行しません。",
      ],
      commands: [
        "node deploy/cloudflare/config.mjs \"$HOME/lh/site.json\"",
        "pnpm --dir apps/edge exec wrangler d1 migrations apply DB --remote --config wrangler.release.json",
        "pnpm --dir apps/warehouse exec wrangler deploy --config wrangler.release.json --secrets-file \"$HOME/lh/warehouse.json\"",
        "pnpm --dir apps/edge exec wrangler deploy --config wrangler.release.json --secrets-file \"$HOME/lh/edge.json\"",
      ],
    },
    connectivity: {
      id: "connectivity",
      title: "疎通確認",
      lines: [
        "通常は dry-run で確認対象と手順だけを表示します。実行は --step connectivity --live を明示した場合だけです。",
        `確認対象: ${origin}/healthz（Access 保護時は 302/401/403 を到達として記録）と ${config.issuer.replace(/\/+$/, "")}/.well-known/openid-configuration（200 と issuer 一致）。`,
        "live 確認は GET のみ・リダイレクト追従なし・タイムアウトありで、認証情報やトークンを送りません。",
        "利用者端末から認証付きで CLI の読み取り確認（SHOW ROLES）と監査履歴の反映も確認します。",
      ],
      commands: [
        "node scripts/stage3d-package-guide.mjs cloudflare --config \"$HOME/lh/site.json\" --step connectivity --live",
      ],
    },
    teardown: {
      id: "teardown",
      title: "安全な撤去の案内",
      lines: lifecycleGuide("cloudflare", "teardown").steps.flatMap((item) => [item.title, ...item.actions]),
      commands: [
        "node scripts/stage3d-package-guide.mjs lifecycle --env cloudflare --phase teardown",
      ],
    },
  };
  return base[step];
}

function connectivityUrl(base, path) {
  return new URL(path, base).toString();
}

async function fetchText(fetchImpl, url, timeoutMs) {
  const response = await fetchImpl(url, {
    method: "GET",
    redirect: "manual",
    headers: { accept: "application/json, text/plain;q=0.5" },
    signal: AbortSignal.timeout(timeoutMs),
  });
  let text = "";
  try {
    if (typeof response.text === "function") text = (await response.text()).slice(0, 65_536);
  } catch {}
  return { status: Number(response.status), text };
}

export async function probeConnectivity({ origin, issuer, fetchImpl = globalThis.fetch, timeoutMs = 10_000 }) {
  const targets = [];
  const errors = [];
  const edgeUrl = connectivityUrl(origin, "/healthz");
  try {
    const { status, text } = await fetchText(fetchImpl, edgeUrl, timeoutMs);
    let ok = false;
    let detail = "";
    if (status === 200) {
      ok = true;
      detail = "HTTP 200";
    } else if ([301, 302, 401, 403].includes(status)) {
      ok = true;
      detail = `HTTP ${status}（Access 等で保護された到達）`;
    } else {
      detail = `HTTP ${status}`;
    }
    if (!ok) errors.push(`edge healthz が想定外の状態です: ${detail}`);
    targets.push({ name: "edge_healthz", url: edgeUrl, status, ok, detail });
  } catch {
    errors.push("edge healthz へ到達できません");
    targets.push({ name: "edge_healthz", url: edgeUrl, status: null, ok: false, detail: "接続失敗" });
  }
  const discoveryUrl = issuer.replace(/\/+$/, "") + "/.well-known/openid-configuration";
  try {
    const { status, text } = await fetchText(fetchImpl, discoveryUrl, timeoutMs);
    if (status !== 200) {
      errors.push(`OIDC discovery が HTTP ${status} です`);
      targets.push({ name: "oidc_discovery", url: discoveryUrl, status, ok: false, detail: `HTTP ${status}` });
    } else {
      let document;
      try {
        document = JSON.parse(text);
      } catch {
        document = null;
      }
      const issuerMatches = typeof document?.issuer === "string" &&
        document.issuer.replace(/\/+$/, "") === issuer.replace(/\/+$/, "");
      if (!issuerMatches) errors.push("OIDC discovery の issuer が設定と一致しません");
      targets.push({
        name: "oidc_discovery",
        url: discoveryUrl,
        status,
        ok: issuerMatches,
        detail: issuerMatches ? "HTTP 200 / issuer 一致" : "HTTP 200 / issuer 不一致",
      });
    }
  } catch {
    errors.push("OIDC discovery へ到達できません");
    targets.push({ name: "oidc_discovery", url: discoveryUrl, status: null, ok: false, detail: "接続失敗" });
  }
  return { schema: CONNECTIVITY_SCHEMA, ok: errors.length === 0, targets, errors };
}

export async function buildCloudflareGuide({ root, configPath, step = "all", live = false, fetchImpl } = {}) {
  const errors = [];
  const warnings = [];
  let config = null;
  if (!configPath) throw new GuideUsageError("--config is required");
  if (live && step !== "connectivity")
    throw new GuideUsageError("--live は --step connectivity と併用してください（標準はローカル dry-run）");
  const steps = step === "all" ? [...CLOUDFLARE_STEPS] : [step];
  if (!steps.every((item) => CLOUDFLARE_STEPS.includes(item)))
    throw new GuideUsageError("unknown --step: " + step);
  try {
    const absolute = resolve(configPath);
    const st = statSync(absolute);
    if (!st.isFile() || lstatSync(absolute).isSymbolicLink()) throw Error("not a regular file");
    if (st.size > 65_536) throw Error("too large");
    config = JSON.parse(readFileSync(absolute, "utf8"));
  } catch {
    errors.push({ code: "invalid_config_file", field: "--config", message: "設定ファイルを読み込めません（通常ファイル・64 KiB 以下）" });
  }
  let validation = { ok: false, errors: [], warnings: [], reservedExampleHost: false };
  if (config !== null) {
    validation = validateSiteConfig(config);
    errors.push(...validation.errors);
    warnings.push(...validation.warnings);
  } else if (!errors.some((error) => error.code === "invalid_config_file")) {
    errors.push({ code: "invalid_config", field: "--config", message: "設定は JSON オブジェクトである必要があります" });
  }
  const repo = inspectCloudflareRepo(root);
  errors.push(...repo.errors);
  const base = {
    schema: GUIDE_SCHEMA,
    mode: live ? "live-connectivity" : "local-dry-run",
    environment: "cloudflare",
    adr: "ADR-0001: Cloudflare は標準経路、ネイティブは第二ターゲット（標準経路を変更しない）",
    config: config && isObject(config) ? { prefix: config.prefix, origin: config.origin, issuer: config.issuer } : null,
    warnings,
    errors,
    executed: { network: false, serviceChanges: false },
    repoChecks: repo.checks,
    steps: [],
  };
  if (errors.length > 0 || !config) {
    return { ...base, ok: false };
  }
  const guideSteps = steps.map((item) => cloudflareStep(item, config, repo.checks));
  let connectivity = null;
  if (live) {
    if (validation.reservedExampleHost) {
      base.errors.push({ code: "reserved_example_host", field: "config", message: "例示用の予約ドメインでは --live を実行しません。実在する設定に置き換えてください" });
      return { ...base, ok: false };
    }
    connectivity = await probeConnectivity({
      origin: config.origin,
      issuer: config.issuer,
      fetchImpl: fetchImpl ?? globalThis.fetch,
    });
    base.executed.network = true;
    base.errors.push(...connectivity.errors.map((message) => ({ code: "connectivity_failed", field: "connectivity", message })));
  }
  return {
    ...base,
    ok: base.errors.length === 0,
    steps: guideSteps,
    connectivity,
  };
}

export function inspectNativeCompose(root) {
  const errors = [];
  const path = join(root, "deploy/native/stack.yaml");
  let text;
  try {
    text = readFileSync(path, "utf8");
  } catch {
    return { ok: false, errors: ["deploy/native/stack.yaml を読めません"], services: [], requiredVars: [], optionalVars: [], images: [] };
  }
  const services = [];
  const lines = text.split(/\r?\n/);
  let inServices = false;
  for (const line of lines) {
    if (/^services:\s*$/.test(line)) { inServices = true; continue; }
    if (inServices) {
      if (/^\S/.test(line) && line.trim() !== "") break;
      const match = /^  ([A-Za-z0-9_-]+):\s*$/.exec(line);
      if (match) services.push(match[1]);
    }
  }
  const expectedServices = ["postgres", "seaweedfs", "create-bucket", "migrate", "lakekeeper", "setup", "audit", "edge"];
  for (const service of expectedServices) {
    if (!services.includes(service)) errors.push(`サービス ${service} がありません`);
  }
  const required = [
    "LH_IMAGE", "LH_HOME", "LH_PORT", "LH_ACCESS", "LH_SECRET", "LH_PG", "LH_KEY",
    "PUBLIC_URL", "BETTER_AUTH_SECRET", "OIDC_ISSUER", "OIDC_CLIENT_ID", "FIRST_ADMIN_SUBJECT",
  ];
  const optional = ["OIDC_CLIENT_SECRET", "MAX_RUNNING_INSTANCES", "DAILY_RUN_SECONDS", "STORAGE_LIMIT_BYTES", "LH_GC_COMMAND"];
  const matchedRequired = [...new Set([...text.matchAll(/\$\{([A-Z0-9_]+):\?/g)].map((match) => match[1]))].sort();
  const optionalVars = optional.filter((name) => text.includes("${" + name));
  for (const name of required) {
    if (!matchedRequired.includes(name)) errors.push(`必須変数 ${name} が Compose で :? 指定されていません`);
  }
  const images = [];
  try {
    images.push(...parseImagePins(text));
  } catch (error) {
    errors.push(error.message);
  }
  const portsLines = lines.filter((line) => /^\s*ports:/.test(line));
  if (portsLines.length !== 1 || !portsLines[0].includes("127.0.0.1:${LH_PORT:?}:8798"))
    errors.push("公開ポートはエッジの 127.0.0.1:${LH_PORT:?}:8798 だけにしてください");
  if (portsLines.some((line) => /0\.0\.0\.0|\[::\]/.test(line))) errors.push("全インタフェースへ公開するポートがあります");
  if (/docker\.sock/.test(text)) errors.push("Docker ソケットのマウントがあります");
  for (const needle of [
    "SHIROKUMA_CATALOG_TYPE: lakekeeper",
    "SHIROKUMA_CATALOG_VERSION: \"0.15.1\"",
    "SHIROKUMA_CATALOG_URI: http://lakekeeper:8181/catalog",
    "SHIROKUMA_WAREHOUSE: shirokuma",
    "SHIROKUMA_EDGE_DATA: /state",
    "ENGINE_COMMAND: /usr/local/bin/shirokuma-server",
    "SHIROKUMA_GC_COMMAND: ${LH_GC_COMMAND:-}",
    "AUDIT_ENGINE_URL: http://audit:8080",
    "umask 077",
    "chmod 0400",
    "${LH_HOME:?}/s3.json",
    "/run/lake/s3.json",
  ]) {
    if (!text.includes(needle)) errors.push(`Compose 設定に必要な定義がありません: ${needle}`);
  }
  for (const forbidden of ["shirokuma-dev", "lakekeeper:lakekeeper", "POSTGRES_PASSWORD: lakekeeper"]) {
    if (text.includes(forbidden)) errors.push("配布用 Compose に開発用固定資格情報が含まれています");
  }
  for (const volume of ["pg", "objects", "edge"]) {
    if (!new RegExp(`^  ${volume}:\\s*$`, "m").test(text)) errors.push(`ボリューム ${volume} がありません`);
  }
  for (const file of ["stack.mjs", "snapshot.mjs", "reset.mjs", "build.sh", "Dockerfile", "setup-stack.sh", "setup-bucket.sh"]) {
    if (!existsSync(join(root, "deploy/native", file))) errors.push(`deploy/native/${file} がありません`);
  }
  return {
    ok: errors.length === 0,
    errors,
    services,
    requiredVars: matchedRequired,
    optionalVars,
    images,
    loopbackPort: portsLines.length === 1 && portsLines[0].includes("127.0.0.1:${LH_PORT:?}:8798"),
  };
}

export function inspectNativeInstance(instanceDir) {
  const errors = [];
  try {
    const st = statSync(instanceDir);
    if (!st.isDirectory()) errors.push("インスタンスはディレクトリではありません");
    if ((st.mode & 0o077) !== 0) errors.push("インスタンスディレクトリは 0700 にしてください");
  } catch {
    return { ok: false, errors: ["インスタンスディレクトリが見つかりません"] };
  }
  const configPath = join(instanceDir, "config.json");
  try {
    const st = lstatSync(configPath);
    if (!st.isFile() || st.isSymbolicLink()) errors.push("config.json は通常ファイルにしてください");
    if ((st.mode & 0o077) !== 0) errors.push("config.json は 0600 にしてください");
  } catch {
    errors.push("config.json が見つかりません");
  }
  try {
    const project = readFileSync(join(instanceDir, "project"), "utf8").trim();
    if (!/^lh-[0-9a-f]{20}$/.test(project)) errors.push("project のインスタンス ID が不正です");
  } catch {
    errors.push("project ファイルが見つかりません");
  }
  const s3 = join(instanceDir, "s3.json");
  if (existsSync(s3)) {
    try {
      const st = lstatSync(s3);
      if (!st.isFile() || st.isSymbolicLink() || (st.mode & 0o077) !== 0) errors.push("s3.json は 0600 の通常ファイルにしてください");
    } catch {
      errors.push("s3.json を確認できません");
    }
  }
  return { ok: errors.length === 0, errors, checkedSecretFiles: true };
}

export function lifecycleGuide(environment, phase) {
  if (!["cloudflare", "native"].includes(environment))
    throw new GuideUsageError("environment は cloudflare または native です");
  const phases = {
    update: {
      title: "更新手順（版固定・停止・互換確認）",
      steps: [
        {
          title: "1. 版と配布物を固定する",
          actions: [
            "現在の版、コミット、pnpm/Cargo ロック、Compose イメージ、設定値の識別子（秘密を除く）を記録する。",
            "新しい配布物を scripts/stage3d-package.mjs build でリポジトリ外へ生成し、verify で許可リスト・SHA-256・Apache-2.0・必須ファイルを確認する。",
            "更新前後で同じ版のイメージ・ロックファイル・設定を使い、旧版で新形式ファイルを開かない。",
          ],
        },
        {
          title: "2. 書き込みを止めて保全する",
          actions: [
            "入口の一般利用を止め、Task・Pipe・GC の新しい実行を止め、実行中の文と Containers が停止するまで待つ。",
            "SHOW OPERATIONS・SHOW WAREHOUSES・SHOW LIMITS と重要表の件数、監査クエリ ID、Iceberg スナップショット/メタデータ、D1/正本、鍵を同じ復旧地点として記録する。",
            "Cloudflare は Account DO・D1 エクスポート・Iceberg メタデータ・参照中 R2・監査名前空間・鍵、Native は stack.mjs backup の暗号化アーカイブと別保管の鍵を用意し、別の空環境で復元試験を行う。",
          ],
        },
        {
          title: "3. 環境別の更新順序",
          actions: environment === "cloudflare"
            ? [
                "内部の管理用経路へ移行する場合は既存手順どおり SHIROKUMA_GC_INTERNAL=1 を使い、凍結 → 旧経路停止 → 対象照合 → 凍結解除の順にし、旧外部経路と混在させない。",
                "D1 の移行を先に適用し、MaintenanceDO の v2 移行と管理用イメージを含む Warehouse Worker、その名前付き入口 MaintenanceEntrypoint を参照する Edge の順にデプロイする。",
                "既存の deploy/cloudflare/config.mjs と Wrangler 設定・workers_dev 無効・秘密ファイル 0600 を維持する（ADR-0001 標準経路を変更しない）。",
              ]
            : [
                "新しいコミットから固定タグのイメージを deploy/native/build.sh でビルドし、旧イメージを保持する。",
                "開発用の compose.yaml/up.sh/env.sh/s3.json ではなく配布用の deploy/native/stack.yaml と stack.mjs を使う。",
                "同一インスタンスへ stack.mjs up で更新し、未知の制御スキーマ版では起動を止める。",
              ],
        },
        {
          title: "4. 更新後の照合と戻し",
          actions: [
            "入口を管理者だけに戻し、ログイン・権限・表と行・履歴・監査配送・未決着操作（SHOW OPERATIONS）を照合する。",
            "失敗時は入口を閉じたまま原因を記録し、更新前バックアップと互換な旧版での別環境復元だけを戻し経路にする。",
            "更新後に書き込みを受け付けた場合は旧環境へ単純に戻さず、下の書込み再開後照合（lifecycle --phase resume）を先に行う。",
          ],
        },
      ],
    },
    restore: {
      title: "空の環境への復旧手順",
      steps: [
        {
          title: "1. 元環境を保持し、空の復元先を用意する",
          actions: [
            "元環境のデータ・正本・鍵を削除せず、書き込みを止めたまま保持する。復元先は未使用の名前・ID・プロジェクトにする。",
            "Cloudflare は復元のたびに新しい16バイトの ACCOUNT_RESTORE_ID を使い、結果用 R2 を新しくし、必要な表 UUID を新規割当する（元カタログと表 UUID を併存させない）。",
            "Native は未作成のインスタンスディレクトリを指定し、stack.mjs restore の新しいプロジェクト ID と専用ボリュームを使う。既存プロジェクト/ボリュームを上書きしない。",
          ],
        },
        {
          title: "2. 認証・秘密・データを復元する",
          actions: environment === "cloudflare"
            ? [
                "隔離した復元先で D1 と Account DO・Iceberg メタデータ・データ・監査を同じ時点へ戻し、D1 の復元先に deploy/clear-auth.sql を適用する。",
                "認証秘密をローテーションし、ACCOUNT_RESTORE_ID を指定して config.mjs から設定を生成する。旧セッションは正本に失効を追記して無効化する。",
                "Pipelines は既存表への接続制約に注意し、過去履歴だけでなく復元後の新規書き込みが履歴へ現れることを確認する。",
              ]
            : [
                "stack.mjs restore は全体の認証に成功してから空の専用ボリュームへ展開し、SQLite 整合性・正本連番・セッション失効を確認する。",
                "認証秘密を更新し、Web・OAuth・端末認可・署名鍵・結果ページを破棄する。利用者・外部 ID・権限・操作台帳は残す。",
                "エラー終了したアーカイブや RESTORING が残る環境では起動しない。別の空の名前で再試行する。",
              ],
        },
        {
          title: "3. 入口を閉じたまま照合する",
          actions: [
            "OIDC のコールバック URI（PUBLIC_URL）と発行者を維持し、管理者だけがログインできる状態で再ログインする。",
            "権限、表と行、履歴、監査反映、操作 ID、未決着操作（SHOW OPERATIONS）を照合し、必要なら ALTER OPERATION '<ID>' RECONCILE を実行する。",
            "未決着やカタログ不一致があれば公開・書込み再開・GC・削除を保留する。失敗時は元環境を維持し、復元先を削除しない。",
          ],
        },
        {
          title: "4. 復元先を正本にする前に",
          actions: [
            "元環境と復元先のどちらに書き込みを再開するかを決め、再開先だけを正本にする。",
            "書込み再開後は旧環境へ単純に戻さず、必ず lifecycle --phase resume の差分照合を行う。",
          ],
        },
      ],
    },
    resume: {
      title: "書込み再開後の照合（旧環境へ単純に戻さない）",
      steps: [
        {
          title: "1. 正本を固定し、両環境の書き込みを止める",
          actions: [
            "書き込みを再開した環境を正本として記録し、旧環境へ単純に戻す・DNS や接続先を切り戻す・バックアップで上書きする操作を行わない。",
            "両環境で書き込みを受け付けた疑いがある場合は直ちに両方の入口と定期実行を止め、データと証跡を上書きせず保持する。",
            "書込み再開時刻、版、復元 ID、最後に確認した操作 ID と監査位置を記録する。",
          ],
        },
        {
          title: "2. 差分を収集する",
          actions: [
            "両環境の操作 ID・クエリ ID・監査イベント ID と時刻、Iceberg の表 UUID・メタデータ位置・スナップショット、行数と決定的なチェックサムを同じ条件で取得する。",
            "Cloudflare は Account DO 正本・D1・監査名前空間と Pipelines の反映遅延、Native は SQLite/PostgreSQL・S3/Lakekeeper・監査履歴を照合する。",
            "再開時刻より後の書き込みがどちらの環境にあり、重複・欠落・未決着がないかを分類する。",
          ],
        },
        {
          title: "3. 操作を照合して確定する",
          actions: [
            "SHOW OPERATIONS と Iceberg の物理証跡で未決着操作を確認し、必要なら ALTER OPERATION '<ID>' RECONCILE を実行する。",
            "再送が必要な場合だけ、同じ操作 ID・同じ SQL・同じ条件で再実行し、二重反映がないことを結果と監査で確認する。",
            "どちらにも確定した書き込みがある場合は、正本を一つに決めて差分を明示的に再適用する。単純なマージや上書きはしない。",
            "照合不能・不明な未決着がある間は削除・GC・公開・旧環境の撤去を保留し、証跡と両環境を保持する。",
          ],
        },
        {
          title: "4. 結果を記録して旧環境を扱う",
          actions: [
            "正本、再開時刻、差分、再適用した操作 ID、未解決事項、照合結果を記録する。",
            "旧環境を残す場合は読み取り専用で凍結し、不要になったことを確認してから安全な撤去手順で専用資源だけを削除する。",
          ],
        },
      ],
    },
    teardown: {
      title: "安全な撤去手順（専用資源だけ）",
      steps: [
        {
          title: "1. 対象と事前確認",
          actions: [
            "環境・プレフィックス・インスタンス ID・作成した専用リソースの一覧を記録し、共有カタログ・共有バケット・他環境の資源を削除対象に含めない。",
            "復元先や照合用の正本がまだ必要か、未決着操作や保全すべき証跡がないかを確認する。",
          ],
        },
        {
          title: "2. 書き込みと稼働を止める",
          actions: environment === "cloudflare"
            ? [
                "必要なら ACCOUNT_MAINTENANCE_FROZEN / CONTAINERS_HALT と既存の停止スイッチを使い、Task・Pipe・GC・Workflow・Cron の新規実行を止める。",
                "実行中の文を終え、SHOW WAREHOUSES と Container の稼働が 0台であることを確認する。",
                "入口のカスタムドメイン・Access・workers.dev 相当を閉じ、監査 Pipelines の配送完了を待つ。",
              ]
            : [
                "stack.mjs stop でエッジとサービスを停止し、実行中の文・Container の稼働が0台であることを確認する。",
                "入口を外部に公開していないこと、バックアップや照合処理が完了していることを確認する。",
              ],
        },
        {
          title: "3. 保持・出力と撤去対象の分離",
          actions: [
            "必要なデータ・監査・操作台帳・バックアップ・復号鍵を別の保護された場所へ保全する。鍵とアーカイブは別保管にする。",
            "共有アカウント資源、共有 R2/S3 バケット、共有カタログ、他インスタンスのボリュームには触れない。",
            "未決着操作（SHOW OPERATIONS）や復元中の印がある場合は撤去しない。",
          ],
        },
        {
          title: "4. 専用資源だけを削除する",
          actions: environment === "cloudflare"
            ? [
                "Edge Worker とカスタムドメイン/Access、Warehouse Worker（MaintenanceDO・管理用 Container イメージを含む）、Workflows/Queues、Pipelines のストリームと sink、専用 D1、専用結果 R2、専用 Basin Catalog とデータ R2（他テーブルが参照していないことを確認し、未完了 multipart upload を中止）、専用の秘密・API トークンを順に削除する。",
                "Basin Catalog は purge だけでは R2 ファイルが残る場合があるため、専用バケットの残存オブジェクトと multipart を確認する。",
                "Cloudflare アカウント全体の設定・共有トークン・共有バケット・他環境は削除しない。",
              ]
            : [
                "そのプロジェクトのラベルが付いたコンテナ・ボリューム・ネットワークだけを停止・削除し、専用イメージタグとインスタンスディレクトリを削除する。",
                "開発用 compose やホスト全体の docker prune、他プロジェクトのボリューム/ネットワークを操作しない。鍵・バックアップは保持方針に従って別途扱う。",
              ],
        },
        {
          title: "5. 残存確認と記録",
          actions: [
            "Cloudflare の Worker/DO/Container・D1・R2・Basin・Pipelines・Workflows・トークン、Native のコンテナ・ボリューム・ネットワーク・イメージ・ディレクトリを一覧し、対象が0件であることを確認する。",
            "請求・使用量の画面で残存料金がないか確認し、削除した資源と残した資源、日時、担当、証跡を記録する。",
            "書込み再開後に旧環境を残している場合は、照合完了まで撤去しない。撤去後に旧環境へ戻さない。",
          ],
        },
      ],
    },
  };
  const selected = phases[phase];
  if (!selected) throw new GuideUsageError("phase は update, restore, resume, teardown のいずれかです");
  const references = [
    "deploy/cloudflare/README.md",
    "deploy/native/README.md",
    "docs/ops/stage3d-update-restore.md",
    "docs/ops/cloudflare-restore.md",
    "docs/ops/production-1a-11.md",
  ];
  return {
    schema: LIFECYCLE_SCHEMA,
    environment,
    phase,
    title: selected.title,
    steps: selected.steps,
    references,
    executed: { network: false, serviceChanges: false },
    note: "このガイドはローカルのチェックリストです。実サービスの操作・削除・公開は行いません。",
  };
}

export function buildNativeGuide({ root, step = "all", instance } = {}) {
  const compose = inspectNativeCompose(root);
  const instanceCheck = instance ? inspectNativeInstance(instance) : null;
  const errors = [...compose.errors, ...(instanceCheck?.errors ?? [])];
  const phases = ["update", "restore", "resume", "teardown"];
  if (step !== "all" && step !== "compose" && !phases.includes(step))
    throw new GuideUsageError("unknown native --step: " + step);
  const lifecycle = (step === "all" || phases.includes(step))
    ? (step === "all" ? phases : [step]).map((phase) => lifecycleGuide("native", phase))
    : [];
  const composeSection = {
    id: "compose",
    title: "ネイティブ Compose 再現（ローカル dry-run）",
    lines: [
      "配布用 Compose は deploy/native/stack.yaml。開発用の compose.yaml / up.sh / env.sh / s3.json / setup-lakekeeper.sh は固定資格情報を含むため配布物に含めず、配布先で使わない。",
      `検証したサービス: ${compose.services.join(", ")}`,
      `必須設定（値は表示しない）: ${compose.requiredVars.join(", ")}`,
      `任意設定: ${compose.optionalVars.join(", ")}`,
      `固定イメージ参照: ${compose.images.join(", ")}`,
      "エッジの公開ポートは 127.0.0.1:${LH_PORT:?}:8798 のみ。DB・オブジェクト・カタログ・監査は内部ネットワークだけで使い、Docker ソケットを渡さない。",
      "stack.mjs init は 0700 のインスタンスディレクトリと 0600 の秘密ファイルを生成する。秘密は表示・Git 管理しない。",
      "scripts/stage3c-live.sh は開発用 deploy/native/env.sh を必須とするため配布先では使わない。3D-03 の開発用ローカル統合試験は元ソースツリーから実行し、配布先では samples/stage3d のサンプルと手順を利用する。",
      "このガイドは Docker やネットワークを操作せず、設定とコマンドだけを確認します。",
    ],
    commands: [
      "export LH_IMAGE=\"shirokumalh-native:<版固定タグ>\"",
      "deploy/native/build.sh \"$LH_IMAGE\"",
      "export PUBLIC_URL=https://<公開オリジン> OIDC_ISSUER=https://<IdP 発行者> OIDC_CLIENT_ID=<クライアント ID> FIRST_ADMIN_SUBJECT=<検証済み sub>",
      "instance=\"$HOME/lake\"",
      "node deploy/native/stack.mjs init \"$instance\"",
      "node deploy/native/stack.mjs up \"$instance\"",
      "node deploy/native/stack.mjs status \"$instance\"",
      "curl -fsS http://127.0.0.1:8798/healthz",
      "node deploy/native/stack.mjs backup \"$instance\" <archive> <key>",
      "node deploy/native/stack.mjs restore <new-instance> <archive> <key>",
    ],
  };
  return {
    schema: GUIDE_SCHEMA,
    mode: "local-dry-run",
    environment: "native",
    adr: "ADR-0001: ネイティブは第二ターゲット（Cloudflare が標準経路）",
    compose: {
      ok: compose.ok,
      services: compose.services,
      requiredVars: compose.requiredVars,
      optionalVars: compose.optionalVars,
      images: compose.images,
      loopbackPort: compose.loopbackPort,
    },
    instance: instanceCheck,
    errors,
    warnings: [],
    executed: { network: false, serviceChanges: false },
    steps: [
      composeSection,
      ...(step === "compose" ? [] : lifecycle.map((item) => ({
        id: item.phase,
        title: item.title,
        lines: item.steps.flatMap((part) => [part.title, ...part.actions]),
        commands: [],
      }))),
    ],
    ok: errors.length === 0,
  };
}

export function renderGuideHuman(result) {
  const lines = [];
  if (result.mode === "local-dry-run") lines.push("モード: ローカル dry-run（外部通信・変更なし）");
  else if (result.mode === "live-connectivity") lines.push("モード: 疎通確認（--live を明示、HTTPS GET のみ）");
  else if (result.mode) lines.push(`モード: ${result.mode}`);
  if (result.environment) lines.push(`環境: ${result.environment}`);
  if (result.adr) lines.push(result.adr);
  if (result.ok !== undefined) lines.push(`結果: ${result.ok ? "OK" : "要確認"}`);
  if (result.errors?.length) {
    lines.push("");
    lines.push("エラー:");
    for (const error of result.errors) {
      if (typeof error === "string") lines.push("- " + error);
      else lines.push(`- [${error.code}] ${error.field ? error.field + ": " : ""}${error.message}`);
    }
  }
  if (result.warnings?.length) {
    lines.push("");
    lines.push("警告:");
    for (const warning of result.warnings) lines.push(`- [${warning.code}] ${warning.field ? warning.field + ": " : ""}${warning.message}`);
  }
  for (const step of result.steps ?? []) {
    lines.push("");
    lines.push(`## ${step.title}`);
    for (const line of [...(step.lines ?? []), ...(step.actions ?? [])]) lines.push("- " + line);
    if (step.commands?.length) {
      lines.push("コマンド（dry-run のため未実行）:");
      for (const command of step.commands) lines.push("  $ " + command);
    }
  }
  if (result.connectivity) {
    lines.push("");
    lines.push("## 疎通結果");
    for (const target of result.connectivity.targets) lines.push(`- ${target.name}: ${target.detail} (${target.url})`);
  }
  if (result.title && !result.steps) lines.push(result.title);
  if (result.note) lines.push("", result.note);
  return lines.join("\n");
}

function parseCli(argv) {
  const [command, ...rest] = argv;
  const flags = {};
  for (let i = 0; i < rest.length; i++) {
    const arg = rest[i];
    if (arg === "--live" || arg === "--json" || arg === "--help" || arg === "-h") {
      flags[arg === "-h" ? "help" : arg.slice(2)] = true;
    } else if (/^--(config|root|step|instance|env|phase)=/.test(arg)) {
      const eq = arg.indexOf("=");
      flags[arg.slice(2, eq)] = arg.slice(eq + 1);
    } else if (["--config", "--root", "--step", "--instance", "--env", "--phase"].includes(arg)) {
      if (i + 1 >= rest.length) throw new GuideUsageError("missing value for " + arg);
      flags[arg.slice(2)] = rest[++i];
    } else {
      throw new GuideUsageError("unknown argument: " + arg);
    }
  }
  return { command, flags };
}

const USAGE = `Usage:
  node scripts/stage3d-package-guide.mjs cloudflare --config FILE [--step all|validate|oidc|basin|pipelines|stage|deploy|connectivity|teardown] [--live] [--root DIR] [--json]
  node scripts/stage3d-package-guide.mjs native [--step all|compose|update|restore|resume|teardown] [--instance DIR] [--root DIR] [--json]
  node scripts/stage3d-package-guide.mjs lifecycle --env cloudflare|native --phase update|restore|resume|teardown [--json]

Defaults are local dry-runs: no network, no service changes, no secret file reads.
--live is allowed only with: cloudflare --step connectivity --live (HTTPS GET only).`;

async function main() {
  const rootDefault = resolve(dirname(fileURLToPath(import.meta.url)), "..");
  let parsed;
  try {
    parsed = parseCli(process.argv.slice(2));
  } catch (error) {
    console.error(String(error.message));
    process.exitCode = 2;
    return;
  }
  const { command, flags } = parsed;
  if (command === "--help" || command === "-h" || flags.help || !command) {
    console.log(USAGE);
    process.exitCode = command ? 0 : 2;
    return;
  }
  try {
    if (command === "cloudflare") {
      if (!flags.config) throw new GuideUsageError("--config is required");
      const result = await buildCloudflareGuide({
        root: flags.root ?? rootDefault,
        configPath: flags.config,
        step: flags.step ?? "all",
        live: Boolean(flags.live),
      });
      console.log(flags.json ? JSON.stringify(result, null, 2) : renderGuideHuman(result));
      if (!result.ok) process.exitCode = 1;
      return;
    }
    if (command === "native") {
      const result = buildNativeGuide({
        root: flags.root ?? rootDefault,
        step: flags.step ?? "all",
        instance: flags.instance,
      });
      console.log(flags.json ? JSON.stringify(result, null, 2) : renderGuideHuman(result));
      if (!result.ok) process.exitCode = 1;
      return;
    }
    if (command === "lifecycle") {
      if (!flags.env || !flags.phase) throw new GuideUsageError("--env and --phase are required");
      const result = lifecycleGuide(flags.env, flags.phase);
      console.log(flags.json ? JSON.stringify(result, null, 2) : renderGuideHuman(result));
      return;
    }
    throw new GuideUsageError("unknown command: " + command);
  } catch (error) {
    if (error instanceof GuideUsageError) {
      console.error(error.message);
      process.exitCode = 2;
    } else {
      console.error(String(error?.message ?? error));
      process.exitCode = 1;
    }
  }
}

const MODULE_PATH = fileURLToPath(import.meta.url);

function isDirectExecution() {
  if (process.argv[1] === undefined) return false;
  try {
    return realpathSync(resolve(process.argv[1])) === realpathSync(MODULE_PATH);
  } catch {
    return false;
  }
}

if (isDirectExecution()) await main();
