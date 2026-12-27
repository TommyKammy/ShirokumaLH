// Local synthetic fixtures for B0-07/08 demo and tests.
// The preflight demo/test materializes existing stage3b-observe fixtures;
// no production or target path is read or written.
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  ENVIRONMENTS,
  INVENTORY_SCHEMA,
  LEDGER_SCHEMA,
  REQUIRED_KINDS,
} from "./teardown.mjs";

function sqlResult(rows, columns, valueOf) {
  return {
    columns: columns.map((name) => ({ name })),
    rows: rows.map((row) => columns.map((column) => valueOf(row, column))),
  };
}

// Same local capture layout accepted by scripts/stage3b-observe.mjs collectBundle.
export function writeCaptureDirFromBundle(dir, bundle) {
  mkdirSync(dir, { recursive: true });
  writeFileSync(
    join(dir, "meta.json"),
    JSON.stringify({
      schema: bundle.schema,
      provenance: bundle.provenance,
      label: bundle.label,
      captured_at: bundle.captured_at,
      window: bundle.window,
      environment: bundle.environment,
      notes: bundle.notes,
    }),
  );
  const automation = structuredClone(bundle.automation);
  const taskHistory = automation.tasks.history;
  delete automation.tasks.history;
  writeFileSync(join(dir, "automation.json"), JSON.stringify(automation));
  writeFileSync(join(dir, "tasks.json"), JSON.stringify(automation.tasks));
  writeFileSync(
    join(dir, "task-history.json"),
    JSON.stringify(
      sqlResult(
        taskHistory,
        ["NAME", "DATABASE_NAME", "SCHEMA_NAME", "RUN_ID", "SCHEDULED_TIME", "STATE", "ERROR_CODE"],
        (row, column) => {
          switch (column) {
            case "NAME":
              return row.name;
            case "DATABASE_NAME":
              return row.database;
            case "SCHEMA_NAME":
              return row.schema;
            case "RUN_ID":
              return row.run_id;
            case "SCHEDULED_TIME":
              return Date.parse(row.scheduled_at);
            case "STATE":
              return row.state;
            case "ERROR_CODE":
              return row.error_code;
            default:
              return null;
          }
        },
      ),
    ),
  );
  const ingestion = structuredClone(bundle.ingestion);
  const loadHistory = ingestion.load_history;
  delete ingestion.load_history;
  writeFileSync(join(dir, "ingestion.json"), JSON.stringify(ingestion));
  writeFileSync(
    join(dir, "load-history.json"),
    JSON.stringify(
      sqlResult(
        loadHistory,
        ["TABLE_NAME", "FILE_NAME", "STATUS", "ROW_COUNT", "ROW_PARSED", "ERROR_COUNT", "QUERY_ID"],
        (row, column) => row[column] ?? null,
      ),
    ),
  );
  writeFileSync(join(dir, "cost.json"), JSON.stringify(bundle.cost));
  writeFileSync(join(dir, "management.json"), JSON.stringify(bundle.management));
  writeFileSync(join(dir, "p95.json"), JSON.stringify({ criteria: bundle.p95.criteria, probes: [] }));
  mkdirSync(join(dir, "probes"), { recursive: true });
  bundle.p95.probes.forEach((probe, index) => {
    writeFileSync(join(dir, "probes", `${index + 1}.json`), JSON.stringify(probe));
  });
  const tail = [
    {
      outcome: "ok",
      cpuTime: 12,
      logs: [{ message: ["GC completed", 0, 0, 3], level: "info", timestamp: 1798272000000 }],
    },
    {
      outcome: "ok",
      cpuTime: 4,
      logs: [{ message: ["pipe_audit_deferred", "synthetic"], level: "warn", timestamp: 1798272060000 }],
    },
  ];
  writeFileSync(join(dir, "tail.jsonl"), `${JSON.stringify(tail[0], null, 2)}\n${JSON.stringify(tail[1], null, 2)}\n`);
}

const ENV_LABEL = {
  source: "source",
  restore: "restore",
};

export function makeSimulatedLedger(options = {}) {
  const resources = [];
  for (const environment of ENVIRONMENTS) {
    for (const kind of REQUIRED_KINDS) {
      resources.push({
        id: `sim-${ENV_LABEL[environment]}-${kind}`,
        kind,
        environment,
        name: `synthetic-${environment}-${kind}`,
        simulated: true,
      });
    }
  }
  return {
    schema: LEDGER_SCHEMA,
    label: options.label ?? "synthetic-local-teardown-rehearsal",
    environments: {
      source: {
        dedicated: true,
        simulated: true,
        namespace: "synthetic-obs-source-dedicated",
      },
      restore: {
        dedicated: true,
        simulated: true,
        namespace: "synthetic-obs-restore-dedicated",
      },
    },
    resources,
    shared_resources: [
      {
        id: "shared-existing-worker",
        kind: "worker",
        environment: "shared",
        name: "existing-shared-worker",
        shared: true,
        simulated: true,
      },
      {
        id: "shared-existing-token",
        kind: "tokens",
        environment: "shared",
        name: "existing-shared-token",
        shared: true,
        simulated: true,
      },
    ],
  };
}

export function makeSimulatedInventory(ledger) {
  const resources = [];
  for (const resource of ledger.resources) {
    if (resource.kind === "tokens") {
      resources.push({
        id: resource.id,
        kind: resource.kind,
        environment: resource.environment,
        name: resource.name,
        simulated: true,
        active: true,
        revoked: false,
      });
    } else {
      resources.push({
        id: resource.id,
        kind: resource.kind,
        environment: resource.environment,
        name: resource.name,
        simulated: true,
      });
    }
  }
  for (const resource of ledger.shared_resources ?? []) {
    resources.push({
      id: resource.id,
      kind: resource.kind,
      environment: resource.environment ?? "shared",
      name: resource.name,
      shared: true,
      simulated: true,
      ...(resource.kind === "tokens" ? { active: true, revoked: false } : {}),
    });
  }
  return {
    schema: INVENTORY_SCHEMA,
    label: "synthetic-local-inventory",
    resources,
  };
}
