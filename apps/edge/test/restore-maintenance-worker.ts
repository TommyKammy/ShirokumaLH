// Local-only 3B-04 Workers maintenance fixture. It is never deployed and is
// gated by an ephemeral per-run key. Normal operation still uses the production
// app entry (src/index.ts); this fixture exists only to invoke the existing
// restore-account transfer API against an isolated Account DO storage.
import { DurableObject } from "cloudflare:workers";
import {
  FIXTURE_STOP_CONFIRMATION,
  FROZEN_ENV,
  TRANSFER_API,
  destinationSummary,
  exportTransfer,
  importTransfer,
  importValidatedParts,
  prepareEmptyDestination,
  validateTransfer,
} from "./restore-storage";

interface MaintenanceEnv {
  ACCOUNT: DurableObjectNamespace;
  ACCOUNT_INSTANCE?: string;
  RESTORE_FIXTURE_KEY?: string;
}

export { WarehouseGateDO, WarmPoolDO } from "../src/warehouse/do";

interface FaultOptions {
  namespace: string;
  manifest: Record<string, unknown>;
  parts: Record<string, unknown>[];
  confirmation?: unknown;
  failVersion: number;
}

export class AccountDO extends DurableObject<MaintenanceEnv> {
  constructor(
    private readonly state: DurableObjectState,
    env: MaintenanceEnv,
  ) {
    super(state, env);
  }

  private storage() {
    return {
      sql: {
        exec: (statement: string, ...args: (string | number | null)[]) => ({
          toArray: () =>
            this.state.storage.sql.exec(statement, ...args).toArray() as Record<string, unknown>[],
        }),
      },
      transactionSync: <T>(work: () => T): T => this.state.storage.transactionSync(work),
    };
  }

  async info() {
    return {
      api: TRANSFER_API,
      summary: destinationSummary(this.storage()),
    };
  }

  async exportParts(
    namespace: string,
    confirmation: unknown,
    rowsPerPart: number,
    physical: unknown,
  ) {
    if (physical === null || physical === undefined || physical === "fixture") {
      throw new Error("real physical mapping is required for Workers maintenance export");
    }
    return exportTransfer(this.storage(), namespace, {
      confirmation: confirmation ?? FIXTURE_STOP_CONFIRMATION,
      rowsPerPart,
      physical,
    });
  }

  async importParts(
    namespace: string,
    manifest: Record<string, unknown>,
    parts: Record<string, unknown>[],
    confirmation: unknown,
  ) {
    const result = importTransfer(this.storage(), namespace, manifest, parts, {
      env: FROZEN_ENV,
      confirmation: confirmation ?? FIXTURE_STOP_CONFIRMATION,
      prepare: (storage, backup) => prepareEmptyDestination(storage as never, backup),
    });
    return { ...result, summary: destinationSummary(this.storage()) };
  }

  async importWithFault(options: FaultOptions) {
    const assembled = validateTransfer(options.manifest, options.parts);
    prepareEmptyDestination(this.storage(), assembled.backup);
    this.state.storage.sql.exec(
      "CREATE TRIGGER stage3b_fail_import BEFORE INSERT ON authz_log " +
        `WHEN NEW.version = ${Number(options.failVersion)} ` +
        "BEGIN SELECT RAISE(ABORT, 'injected transfer failure'); END",
    );
    try {
      importValidatedParts(
        this.storage(),
        options.namespace,
        options.manifest,
        options.parts,
        options.confirmation ?? FIXTURE_STOP_CONFIRMATION,
      );
      throw new Error("expected injected transfer failure");
    } finally {
      this.state.storage.sql.exec("DROP TRIGGER IF EXISTS stage3b_fail_import");
    }
  }

  async summary() {
    return destinationSummary(this.storage());
  }
}

function json(value: unknown, status = 200): Response {
  return Response.json(value, { status });
}

async function readJson(request: Request): Promise<Record<string, unknown>> {
  const body = (await request.json().catch(() => null)) as Record<string, unknown> | null;
  if (body === null || typeof body !== "object") throw new Error("invalid request body");
  return body;
}

export default {
  async fetch(request: Request, env: MaintenanceEnv): Promise<Response> {
    const url = new URL(request.url);
    if (!url.pathname.startsWith("/__stage3b_restore/")) {
      return new Response("not found", { status: 404 });
    }
    if (request.method === "GET" && url.pathname === "/__stage3b_restore/health") {
      return new Response("ok");
    }
    const key = env.RESTORE_FIXTURE_KEY ?? "";
    if (!key || request.headers.get("x-restore-key") !== key) {
      return new Response(null, { status: 403 });
    }
    if (request.method !== "POST") return new Response(null, { status: 405 });
    const stub = env.ACCOUNT.get(env.ACCOUNT.idFromName(env.ACCOUNT_INSTANCE || "account"));
    const account = stub as unknown as {
      info(): Promise<unknown>;
      exportParts(namespace: string, confirmation: unknown, rowsPerPart: number, physical: unknown): Promise<unknown>;
      importParts(namespace: string, manifest: Record<string, unknown>, parts: Record<string, unknown>[], confirmation: unknown): Promise<unknown>;
      importWithFault(options: FaultOptions): Promise<unknown>;
      summary(): Promise<unknown>;
    };
    try {
      switch (url.pathname) {
        case "/__stage3b_restore/info":
          return json(await account.info());
        case "/__stage3b_restore/summary":
          return json(await account.summary());
        case "/__stage3b_restore/export": {
          const body = await readJson(request);
          return json(
            await account.exportParts(
              String(body.namespace ?? ""),
              body.confirmation,
              Number(body.rowsPerPart ?? 64),
              body.physical ?? null,
            ),
          );
        }
        case "/__stage3b_restore/import": {
          const body = await readJson(request);
          return json(
            await account.importParts(
              String(body.namespace ?? ""),
              body.manifest as Record<string, unknown>,
              body.parts as Record<string, unknown>[],
              body.confirmation,
            ),
          );
        }
        case "/__stage3b_restore/import-fault": {
          const body = await readJson(request);
          return json(
            await account.importWithFault({
              namespace: String(body.namespace ?? ""),
              manifest: body.manifest as Record<string, unknown>,
              parts: body.parts as Record<string, unknown>[],
              confirmation: body.confirmation,
              failVersion: Number(body.failVersion ?? 2),
            }),
          );
        }
        default:
          return new Response("not found", { status: 404 });
      }
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      return json({ error: message }, 500);
    }
  },
};
