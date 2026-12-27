// Local-only teardown rehearsal for Stage 3E-01B B0-08.
// Works exclusively with a dedicated simulated-resource ledger and simulated
// inventory snapshots. It never contacts Cloudflare or any external system.
import { arr, canonicalJson, clone, isObject, nonEmpty, sha256Text } from "./util.mjs";

export const LEDGER_SCHEMA = "observation-evidence-ledger/v1";
export const PLAN_SCHEMA = "observation-evidence-plan/v1";
export const INVENTORY_SCHEMA = "observation-evidence-inventory/v1";
export const RESULT_SCHEMA = "observation-evidence-teardown/v1";
export const ENVIRONMENTS = ["source", "restore"];
export const REQUIRED_KINDS = [
  "worker",
  "workflows",
  "d1",
  "r2_buckets",
  "container_app",
  "pipelines",
  "tokens",
  "durable_objects",
  "pipeline_streams",
  "pipeline_sinks",
  "audit_destinations",
  "scheduled_processes",
];

const KIND_ALIASES = new Map([
  ["workers", "worker"],
  ["workflow", "workflows"],
  ["d1_database", "d1"],
  ["d1_databases", "d1"],
  ["r2", "r2_buckets"],
  ["r2_bucket", "r2_buckets"],
  ["container", "container_app"],
  ["container_apps", "container_app"],
  ["pipeline", "pipelines"],
  ["do", "durable_objects"],
  ["durable_object", "durable_objects"],
  ["durable_object_namespace", "durable_objects"],
  ["durable_object_namespaces", "durable_objects"],
  ["do_namespace", "durable_objects"],
  ["worker_do", "durable_objects"],
  ["workers_do", "durable_objects"],
  ["pipeline_stream", "pipeline_streams"],
  ["stream", "pipeline_streams"],
  ["pipeline_sink", "pipeline_sinks"],
  ["sink", "pipeline_sinks"],
  ["audit", "audit_destinations"],
  ["audit_destination", "audit_destinations"],
  ["audit_bucket", "audit_destinations"],
  ["audit_log", "audit_destinations"],
  ["audit_logs", "audit_destinations"],
  ["audit_store", "audit_destinations"],
  ["audit_sink", "audit_destinations"],
  ["scheduled", "scheduled_processes"],
  ["scheduled_process", "scheduled_processes"],
  ["scheduled_task", "scheduled_processes"],
  ["scheduled_tasks", "scheduled_processes"],
  ["schedule", "scheduled_processes"],
  ["cron", "scheduled_processes"],
  ["cron_trigger", "scheduled_processes"],
  ["cron_triggers", "scheduled_processes"],
  ["cron_job", "scheduled_processes"],
  ["cron_jobs", "scheduled_processes"],
]);

function failure(code, message, details) {
  return { code, message, ...(details === undefined ? {} : { details }) };
}

function compareText(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

function canonicalKind(kind) {
  if (typeof kind !== "string") return kind;
  return KIND_ALIASES.get(kind) ?? kind;
}

function supportedKind(kind) {
  return REQUIRED_KINDS.includes(canonicalKind(kind));
}

function actionForKind(kind) {
  return canonicalKind(kind) === "tokens" ? "revoke" : "delete";
}

function tokenState(item) {
  if (!isObject(item)) return { state: "invalid" };
  const hasActive = typeof item.active === "boolean";
  const hasRevoked = typeof item.revoked === "boolean";
  if (!hasActive && !hasRevoked) return { state: "missing_evidence" };
  if (hasRevoked && item.revoked === true) {
    if (hasActive && item.active === true) return { state: "contradiction" };
    return { state: "revoked" };
  }
  if (hasRevoked && item.revoked === false) {
    if (hasActive && item.active === false) return { state: "contradiction" };
    if (hasActive && item.active === true) return { state: "active" };
    return { state: "active" };
  }
  // active boolean without revoked boolean: no explicit revocation evidence.
  return { state: "missing_evidence" };
}

export function validateLedger(ledger) {
  const failures = [];
  if (!isObject(ledger)) {
    return { valid: false, failures: [failure("invalid_ledger", "台帳がオブジェクトではありません")] };
  }
  if (ledger.schema !== LEDGER_SCHEMA) {
    failures.push(failure("invalid_ledger_schema", `台帳 schema は ${LEDGER_SCHEMA} である必要があります`));
  }
  const environments = ledger.environments;
  if (!isObject(environments)) {
    failures.push(failure("missing_ledger_environments", "台帳に environments がありません"));
  } else {
    const namespaces = new Map();
    for (const envName of ENVIRONMENTS) {
      const env = environments[envName];
      if (!isObject(env)) {
        failures.push(failure(`missing_ledger_environment:${envName}`, `専用環境 ${envName} が台帳にありません`));
        continue;
      }
      if (env.dedicated !== true) {
        failures.push(failure(`ledger_environment_not_dedicated:${envName}`, `${envName} が専用環境として宣言されていません`));
      }
      if (env.simulated !== true) {
        failures.push(failure(`ledger_environment_not_simulated:${envName}`, `${envName} が模擬環境として宣言されていません`));
      }
      if (!nonEmpty(env.namespace)) {
        failures.push(failure(`ledger_environment_namespace_missing:${envName}`, `${envName} の namespace がありません`));
      } else if (namespaces.has(env.namespace)) {
        failures.push(
          failure(`ledger_environment_namespace_conflict:${envName}`, `${envName} の namespace が重複しています`),
        );
      } else {
        namespaces.set(env.namespace, envName);
      }
    }
  }

  const resources = arr(ledger.resources);
  if (!Array.isArray(ledger.resources) || resources.length === 0) {
    failures.push(failure("missing_ledger_resources", "台帳に専用資源 resources がありません"));
  }
  const ids = new Set();
  const kindsByEnv = new Map(ENVIRONMENTS.map((name) => [name, new Set()]));
  for (const resource of resources) {
    if (!isObject(resource)) {
      failures.push(failure("invalid_ledger_resource", "台帳の資源がオブジェクトではありません"));
      continue;
    }
    const id = nonEmpty(resource.id) ? resource.id : null;
    if (id === null) {
      failures.push(failure("invalid_ledger_resource", "台帳資源に id がありません"));
      continue;
    }
    if (ids.has(id)) failures.push(failure(`duplicate_ledger_id:${id}`, `台帳 ID ${id} が重複しています`));
    ids.add(id);
    if (!nonEmpty(resource.kind) || !supportedKind(resource.kind)) {
      failures.push(failure(`invalid_resource_kind:${id}`, `台帳資源 ${id} の kind が不正です`));
    }
    if (!ENVIRONMENTS.includes(resource.environment)) {
      failures.push(failure(`invalid_resource_environment:${id}`, `台帳資源 ${id} の環境が source/restore ではありません`));
    } else if (nonEmpty(resource.kind) && supportedKind(resource.kind)) {
      kindsByEnv.get(resource.environment).add(canonicalKind(resource.kind));
    }
    if (!nonEmpty(resource.name)) {
      failures.push(failure(`ledger_resource_name_missing:${id}`, `台帳資源 ${id} の name がありません`));
    }
    if (resource.simulated !== true) {
      failures.push(failure(`ledger_resource_not_simulated:${id}`, `台帳資源 ${id} が模擬資源として宣言されていません`));
    }
    if (resource.shared === true) {
      failures.push(failure(`shared_resource_in_ledger_resources:${id}`, `共有資源 ${id} を撤去対象の resources に含めています`));
    }
    if (resource.protected === true) {
      failures.push(failure("protected_flag_not_allowed", `台帳資源 ${id} に未対応の protected 指定があります`, { id }));
    }
  }
  for (const envName of ENVIRONMENTS) {
    if (!isObject(environments?.[envName])) continue;
    for (const kind of REQUIRED_KINDS) {
      if (!kindsByEnv.get(envName).has(kind)) {
        failures.push(
          failure(`missing_ledger_resource_kind:${envName}:${kind}`, `${envName} の台帳に ${kind} がありません`),
        );
      }
    }
  }

  const sharedResources = ledger.shared_resources === undefined ? [] : ledger.shared_resources;
  if (!Array.isArray(sharedResources)) {
    failures.push(failure("invalid_shared_resources", "shared_resources は配列である必要があります"));
  } else {
    for (const resource of sharedResources) {
      if (!isObject(resource)) {
        failures.push(failure("invalid_shared_resource", "共有資源がオブジェクトではありません"));
        continue;
      }
      const id = nonEmpty(resource.id) ? resource.id : null;
      if (id === null) {
        failures.push(failure("invalid_shared_resource", "共有資源に id がありません"));
        continue;
      }
      if (ids.has(id)) {
        failures.push(failure(`shared_dedicated_id_conflict:${id}`, `共有資源 ID ${id} が専用資源と衝突しています`));
      }
      ids.add(id);
      if (resource.shared !== true) {
        failures.push(failure(`shared_resource_not_marked:${id}`, `共有資源 ${id} に shared: true がありません`));
      }
      if (resource.protected === true) {
        failures.push(failure("protected_flag_not_allowed", `共有資源 ${id} に未対応の protected 指定があります`, { id }));
      }
      if (resource.simulated !== true) {
        failures.push(failure(`shared_resource_not_simulated:${id}`, `共有資源 ${id} が模擬資源として宣言されていません`));
      }
      if (!nonEmpty(resource.kind) || !supportedKind(resource.kind)) {
        failures.push(failure(`invalid_shared_resource_kind:${id}`, `共有資源 ${id} の kind が不正です`));
      }
      if (!nonEmpty(resource.name)) {
        failures.push(failure(`shared_resource_name_missing:${id}`, `共有資源 ${id} の name がありません`));
      }
    }
  }
  return { valid: failures.length === 0, failures };
}

function planCore(ledger) {
  const actions = ledger.resources
    .map((resource) => ({
      id: resource.id,
      kind: resource.kind,
      environment: resource.environment,
      name: resource.name,
      action: actionForKind(resource.kind),
      simulated: true,
    }))
    .sort(
      (a, b) =>
        compareText(a.environment, b.environment) || compareText(a.kind, b.kind) || compareText(a.id, b.id),
    );
  const sharedResources = arr(ledger.shared_resources)
    .map((resource) => ({
      id: resource.id,
      kind: resource.kind,
      environment: resource.environment ?? "shared",
      name: resource.name,
      shared: true,
      simulated: true,
    }))
    .sort((a, b) => compareText(a.environment, b.environment) || compareText(a.kind, b.kind) || compareText(a.id, b.id));
  return { actions, sharedResources };
}

export function createTeardownPlan(ledger) {
  const validation = validateLedger(ledger);
  if (!validation.valid) {
    return { ok: false, verdict: "HALTED", failures: validation.failures, plan: null };
  }
  const ledgerDigest = sha256Text(canonicalJson(ledger));
  const { actions, sharedResources } = planCore(ledger);
  const core = {
    ledger_schema: ledger.schema,
    ledger_digest: ledgerDigest,
    actions,
    shared_resources: sharedResources,
  };
  const plan = {
    schema: PLAN_SCHEMA,
    label: ledger.label ?? null,
    ...core,
    plan_digest: sha256Text(canonicalJson(core)),
  };
  return { ok: true, verdict: "PASS", failures: [], plan };
}

function validatePlanAgainstLedger(plan, ledger) {
  const failures = [];
  const expected = createTeardownPlan(ledger);
  if (!expected.ok) return { valid: false, failures: expected.failures };
  if (!isObject(plan)) {
    return { valid: false, failures: [failure("invalid_plan", "撤去計画がオブジェクトではありません")] };
  }
  if (plan.schema !== PLAN_SCHEMA) {
    failures.push(failure("invalid_plan_schema", `撤去計画 schema は ${PLAN_SCHEMA} である必要があります`));
  }
  if (plan.ledger_digest !== expected.plan.ledger_digest) {
    failures.push(failure("plan_ledger_mismatch", "撤去計画が現在の台帳と一致しません"));
  }
  const planCoreObject = {
    ledger_schema: plan.ledger_schema,
    ledger_digest: plan.ledger_digest,
    actions: plan.actions,
    shared_resources: plan.shared_resources,
  };
  if (plan.plan_digest !== sha256Text(canonicalJson(planCoreObject))) {
    failures.push(failure("plan_digest_mismatch", "撤去計画の digest が一致しません"));
  }
  if (canonicalJson(plan.actions) !== canonicalJson(expected.plan.actions)) {
    failures.push(failure("plan_actions_mismatch", "撤去計画の対象一覧が台帳から生成される計画と一致しません"));
  }
  if (canonicalJson(plan.shared_resources) !== canonicalJson(expected.plan.shared_resources)) {
    failures.push(failure("plan_shared_mismatch", "撤去計画の共有資源一覧が台帳と一致しません"));
  }
  const sharedIds = new Set(arr(plan.shared_resources).map((item) => item?.id));
  for (const action of arr(plan.actions)) {
    if (sharedIds.has(action?.id)) {
      failures.push(failure("shared_resource_in_plan", `共有資源 ${action.id} が撤去計画に含まれています`));
    }
  }
  return { valid: failures.length === 0, failures };
}

function validateInventoryShape(inventory) {
  const failures = [];
  if (!isObject(inventory)) {
    return { valid: false, failures: [failure("invalid_inventory", "模擬一覧がオブジェクトではありません")] };
  }
  if (inventory.schema !== INVENTORY_SCHEMA) {
    failures.push(failure("invalid_inventory_schema", `模擬一覧 schema は ${INVENTORY_SCHEMA} である必要があります`));
  }
  if (!Array.isArray(inventory.resources)) {
    failures.push(failure("invalid_inventory_resources", "模擬一覧に resources 配列がありません"));
  }
  return { valid: failures.length === 0, failures };
}

function validateInventoryAgainstLedger(ledger, inventory) {
  const shape = validateInventoryShape(inventory);
  const failures = [...shape.failures];
  if (!shape.valid && (!isObject(inventory) || !Array.isArray(inventory.resources))) {
    return { failures, itemsById: new Map(), dedicated: new Map(), shared: new Map() };
  }
  const dedicated = new Map(arr(ledger.resources).map((resource) => [resource.id, resource]));
  const shared = new Map(arr(ledger.shared_resources).map((resource) => [resource.id, resource]));
  const itemsById = new Map();
  if (Array.isArray(inventory.resources)) {
    for (const item of inventory.resources) {
      if (!isObject(item)) {
        failures.push(failure("invalid_inventory_resource", "模擬資源がオブジェクトではありません"));
        continue;
      }
      if (!nonEmpty(item.id) || !nonEmpty(item.kind) || !nonEmpty(item.environment)) {
        failures.push(failure("invalid_inventory_resource", "模擬資源に id / kind / environment がありません"));
        continue;
      }
      if (itemsById.has(item.id)) {
        failures.push(failure("duplicate_inventory_id", `模擬一覧 ID ${item.id} が重複しています`, { id: item.id }));
        continue;
      }
      if (item.simulated !== true) {
        failures.push(failure("non_simulated_inventory_resource", `模擬一覧の ${item.id} が simulated: true ではありません`, { id: item.id }));
      }
      if (item.protected === true) {
        failures.push(failure("protected_flag_not_allowed", `模擬一覧の ${item.id} に未対応の protected 指定があります`, { id: item.id }));
      }
      itemsById.set(item.id, item);

      const dedicatedResource = dedicated.get(item.id);
      const sharedResource = shared.get(item.id);
      if (dedicatedResource !== undefined) {
        if (item.shared === true) {
          failures.push(
            failure("shared_resource_conflict", `専用資源 ${item.id} が模擬一覧で共有扱いになっています`, { id: item.id }),
          );
        }
        if (item.kind !== dedicatedResource.kind || item.environment !== dedicatedResource.environment) {
          failures.push(
            failure("resource_identity_mismatch", `資源 ${item.id} の kind または環境が台帳と一致しません`, {
              id: item.id,
              expected_kind: dedicatedResource.kind,
              actual_kind: item.kind,
              expected_environment: dedicatedResource.environment,
              actual_environment: item.environment,
            }),
          );
        }
        if (!nonEmpty(item.name)) {
          failures.push(failure("resource_name_missing", `資源 ${item.id} の name がありません`, { id: item.id }));
        } else if (item.name !== dedicatedResource.name) {
          failures.push(failure("resource_identity_mismatch", `資源 ${item.id} の name が台帳と一致しません`, { id: item.id }));
        }
        if (canonicalKind(dedicatedResource.kind) === "tokens") {
          const state = tokenState(item).state;
          if (state === "missing_evidence") {
            failures.push(
              failure("missing_revocation_evidence", `認証情報 ${item.id} の失効証拠（revoked）がありません`, { id: item.id }),
            );
          } else if (state === "contradiction") {
            failures.push(
              failure("token_state_contradiction", `認証情報 ${item.id} の active/revoked が矛盾しています`, { id: item.id }),
            );
          } else if (state === "invalid") {
            failures.push(failure("invalid_token_state", `認証情報 ${item.id} の状態が不正です`, { id: item.id }));
          }
        }
      } else if (sharedResource !== undefined) {
        if (item.shared !== true) {
          failures.push(
            failure("shared_resource_not_marked_in_inventory", `共有資源 ${item.id} に shared: true がありません`, { id: item.id }),
          );
        }
        if (item.kind !== sharedResource.kind || item.environment !== (sharedResource.environment ?? "shared")) {
          failures.push(
            failure("resource_identity_mismatch", `共有資源 ${item.id} の kind または環境が台帳と一致しません`, {
              id: item.id,
            }),
          );
        }
        if (!nonEmpty(item.name)) {
          failures.push(failure("resource_name_missing", `共有資源 ${item.id} の name がありません`, { id: item.id }));
        } else if (item.name !== sharedResource.name) {
          failures.push(failure("resource_identity_mismatch", `共有資源 ${item.id} の name が台帳と一致しません`, { id: item.id }));
        }
      } else {
        failures.push(
          failure("unledgered_resource", `台帳にない資源 ${item.id} が模擬一覧にあります。安全停止します`, { id: item.id, kind: item.kind }),
        );
      }
    }
  }
  for (const resource of arr(ledger.resources)) {
    if (canonicalKind(resource.kind) !== "tokens") continue;
    if (!itemsById.has(resource.id)) {
      failures.push(
        failure("missing_revocation_evidence", `専用認証情報 ${resource.id} が模擬一覧にありません（失効証拠欠落）`, {
          id: resource.id,
        }),
      );
    }
  }
  return { failures, itemsById, dedicated, shared };
}

function missingDeclaredShared(sharedMap, itemsById) {
  const failures = [];
  for (const id of sharedMap.keys()) {
    if (!itemsById.has(id)) {
      failures.push(failure("shared_resource_missing", `共有資源 ${id} が再一覧にありません`, { id }));
    }
  }
  return failures;
}

function verifyInventoryState({ ledger, plan, inventory, beforeInventory }) {
  const planCheck = validatePlanAgainstLedger(plan, ledger);
  if (!planCheck.valid) {
    return { verdict: "FAIL", failures: planCheck.failures, residual_resources: [], tokens_revoked: false, shared_resources_preserved: false };
  }
  const check = validateInventoryAgainstLedger(ledger, inventory);
  const failures = [...check.failures];
  const sharedMissing = missingDeclaredShared(check.shared, check.itemsById);
  failures.push(...sharedMissing);

  let sharedPreserved = sharedMissing.length === 0 && check.failures.every((item) => !String(item.code).startsWith("shared_"));
  if (beforeInventory !== undefined) {
    const beforeShape = validateInventoryShape(beforeInventory);
    if (!beforeShape.valid) {
      failures.push(...beforeShape.failures);
      sharedPreserved = false;
    } else {
      const beforeCheck = validateInventoryAgainstLedger(ledger, beforeInventory);
      failures.push(...beforeCheck.failures);
      const beforeSharedMissing = missingDeclaredShared(beforeCheck.shared, beforeCheck.itemsById);
      for (const item of beforeSharedMissing) {
        failures.push(failure(item.code, `比較元の模擬一覧: ${item.message}`, item.details));
      }
      if (beforeCheck.failures.length > 0 || beforeSharedMissing.length > 0) {
        sharedPreserved = false;
      }
      for (const sharedId of check.shared.keys()) {
        const before = beforeCheck.itemsById.get(sharedId);
        const after = check.itemsById.get(sharedId);
        if (before === undefined) {
          // Already recorded as shared_resource_missing for the before snapshot.
          sharedPreserved = false;
          continue;
        }
        if (after === undefined || canonicalJson(before) !== canonicalJson(after)) {
          failures.push(
            failure("shared_resource_modified", `共有資源 ${sharedId} が模擬撤去の前後で変化しています`, { id: sharedId }),
          );
          sharedPreserved = false;
        }
      }
    }
  }

  const residual = [];
  const tokensNotRevoked = [];
  for (const resource of arr(ledger.resources)) {
    const item = check.itemsById.get(resource.id);
    if (canonicalKind(resource.kind) === "tokens") {
      if (item === undefined) {
        tokensNotRevoked.push(resource.id);
        continue;
      }
      const state = tokenState(item).state;
      if (state !== "revoked") {
        residual.push(item.id);
        tokensNotRevoked.push(item.id);
      }
      continue;
    }
    if (item !== undefined) residual.push(item.id);
  }
  if (residual.length > 0) {
    failures.push(
      failure("residual_resources", `模擬撤去後に残存資源が ${residual.length} 件あります`, { residual }),
    );
  }
  const tokensRevoked = tokensNotRevoked.length === 0;
  if (!tokensRevoked) {
    failures.push(
      failure("tokens_not_revoked", `失効が証明されていない認証情報が ${tokensNotRevoked.length} 件あります`, {
        not_revoked: tokensNotRevoked,
      }),
    );
  }
  return {
    verdict: failures.length === 0 ? "PASS" : "FAIL",
    failures,
    residual_resources: residual,
    tokens_revoked: tokensRevoked,
    shared_resources_preserved: sharedPreserved,
    checked_resources: [...new Set(arr(ledger.resources).map((resource) => canonicalKind(resource.kind)))].sort(),
  };
}

export function verifyTeardown({ ledger, plan, inventory, beforeInventory }) {
  const state = verifyInventoryState({ ledger, plan, inventory, beforeInventory });
  return {
    schema: RESULT_SCHEMA,
    command: "teardown-verify",
    simulated: true,
    verdict: state.verdict,
    ledger_digest: plan?.ledger_digest ?? null,
    plan_digest: plan?.plan_digest ?? null,
    checked_resources: state.checked_resources ?? [],
    residual_resources: state.residual_resources ?? [],
    tokens_revoked: state.tokens_revoked === true,
    shared_resources_preserved: state.shared_resources_preserved === true,
    failures: state.failures,
  };
}

export function applyTeardown({ ledger, plan, inventory }) {
  const planCheck = validatePlanAgainstLedger(plan, ledger);
  if (!planCheck.valid) {
    return {
      schema: RESULT_SCHEMA,
      command: "teardown-apply",
      simulated: true,
      verdict: "HALTED",
      halted: true,
      ledger_digest: plan?.ledger_digest ?? null,
      plan_digest: plan?.plan_digest ?? null,
      actions_applied: [],
      skipped: [],
      already_clean: false,
      tokens_revoked: false,
      residual_resources: [],
      shared_resources_preserved: false,
      failures: planCheck.failures,
      after_inventory: null,
    };
  }
  const inventoryCheck = validateInventoryAgainstLedger(ledger, inventory);
  const sharedMissing = missingDeclaredShared(inventoryCheck.shared, inventoryCheck.itemsById);
  const haltFailures = [...inventoryCheck.failures, ...sharedMissing];
  if (haltFailures.length > 0) {
    return {
      schema: RESULT_SCHEMA,
      command: "teardown-apply",
      simulated: true,
      verdict: "HALTED",
      halted: true,
      ledger_digest: plan.ledger_digest,
      plan_digest: plan.plan_digest,
      actions_applied: [],
      skipped: [],
      already_clean: false,
      tokens_revoked: false,
      residual_resources: [],
      shared_resources_preserved: false,
      failures: haltFailures,
      after_inventory: null,
    };
  }

  const after = clone(inventory);
  const applied = [];
  const skipped = [];
  const nextResources = [];
  for (const item of after.resources) {
    const action = arr(plan.actions).find((entry) => entry.id === item.id);
    if (action === undefined) {
      nextResources.push(item);
      continue;
    }
    if (action.action === "revoke") {
      const state = tokenState(item).state;
      if (state === "active") {
        nextResources.push({ ...item, active: false, revoked: true });
        applied.push({ id: item.id, action: "revoke" });
      } else if (state === "revoked") {
        nextResources.push(item);
        skipped.push({ id: item.id, action: "revoke", reason: "already_revoked" });
      }
      continue;
    }
    applied.push({ id: item.id, action: "delete" });
  }
  for (const action of arr(plan.actions)) {
    if (!arr(inventory.resources).some((item) => item.id === action.id)) {
      skipped.push({ id: action.id, action: action.action, reason: "already_absent" });
    }
  }
  after.resources = nextResources;
  const verification = verifyInventoryState({
    ledger,
    plan,
    inventory: after,
    beforeInventory: inventory,
  });
  const failures = [...verification.failures];
  return {
    schema: RESULT_SCHEMA,
    command: "teardown-apply",
    simulated: true,
    verdict: failures.length === 0 ? "PASS" : "FAIL",
    halted: false,
    ledger_digest: plan.ledger_digest,
    plan_digest: plan.plan_digest,
    actions_applied: applied,
    skipped,
    already_clean: applied.length === 0,
    tokens_revoked: verification.tokens_revoked === true,
    residual_resources: verification.residual_resources ?? [],
    shared_resources_preserved: verification.shared_resources_preserved === true,
    checked_resources: verification.checked_resources ?? [],
    failures,
    after_inventory: after,
  };
}
