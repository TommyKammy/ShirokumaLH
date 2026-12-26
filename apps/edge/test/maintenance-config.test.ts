// 3B-01 / ADR-0003: Cloudflare 設定生成の経路（内部バインディング、旧HTTPS/VPC、凍結）を一時領域で検査する。
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const root = fileURLToPath(new URL("../../../", import.meta.url));
const sources = {
  config: readFileSync(join(root, "deploy/cloudflare/config.mjs"), "utf8"),
  example: readFileSync(join(root, "deploy/cloudflare/example.json"), "utf8"),
  edge: readFileSync(join(root, "apps/edge/wrangler.jsonc"), "utf8"),
  warehouse: readFileSync(join(root, "apps/warehouse/wrangler.jsonc"), "utf8"),
};
const site = JSON.parse(sources.example) as { prefix: string };

function workspace() {
  const dir = mkdtempSync(join(tmpdir(), "shirokuma-config-"));
  mkdirSync(join(dir, "deploy/cloudflare"), { recursive: true });
  mkdirSync(join(dir, "apps/edge"), { recursive: true });
  mkdirSync(join(dir, "apps/warehouse"), { recursive: true });
  writeFileSync(join(dir, "deploy/cloudflare/config.mjs"), sources.config);
  writeFileSync(join(dir, "deploy/cloudflare/example.json"), sources.example);
  writeFileSync(join(dir, "apps/edge/wrangler.jsonc"), sources.edge);
  writeFileSync(join(dir, "apps/warehouse/wrangler.jsonc"), sources.warehouse);
  return dir;
}

function generate(dir: string, vars: Record<string, string> = {}) {
  execFileSync(
    process.execPath,
    [
      join(dir, "deploy/cloudflare/config.mjs"),
      join(dir, "deploy/cloudflare/example.json"),
      "--check",
    ],
    { cwd: dir, env: vars, stdio: "pipe" },
  );
  return {
    edge: JSON.parse(readFileSync(join(dir, "apps/edge/wrangler.check.json"), "utf8")),
    warehouse: JSON.parse(readFileSync(join(dir, "apps/warehouse/wrangler.check.json"), "utf8")),
  };
}

function withWorkspace(run: (dir: string) => void) {
  const dir = workspace();
  try {
    run(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

describe("Cloudflare設定生成: 管理用の経路と凍結", () => {
  it("既定は既存どおり管理用の経路を有効にせず、管理用のContainer定義だけを持つ", () => {
    withWorkspace((dir) => {
      const { edge, warehouse } = generate(dir);
      expect(edge.vars.GC_ENGINE_URL).toBeUndefined();
      expect(edge.services).toBeUndefined();
      expect(edge.vpc_services).toBeUndefined();
      expect(edge.workflows.some((w: { binding: string }) => w.binding === "GC_WORKFLOW")).toBe(false);
      expect(edge.triggers.crons).toEqual(["* * * * *"]);
      const maintenance = warehouse.containers.find((c: { class_name: string }) => c.class_name === "MaintenanceDO");
      expect(maintenance).toMatchObject({
        scheduling_policy: "durable_object",
        images: { maintenance: { dockerfile: "./container/Dockerfile.maintenance", build_context: "./container" } },
      });
      expect(warehouse.durable_objects.bindings).toContainEqual({ name: "MAINTENANCE", class_name: "MaintenanceDO" });
      expect(warehouse.migrations).toContainEqual({ tag: "v2", new_sqlite_classes: ["MaintenanceDO"] });
    });
  });

  it("内部経路はGC_SERVICEをWarehouse Workerのサービスバインディングにし、外部ホストのURLを設定しない", () => {
    withWorkspace((dir) => {
      const { edge } = generate(dir, { SHIROKUMA_GC_INTERNAL: "1" });
      expect(edge.services).toEqual([
        { binding: "GC_SERVICE", service: `${site.prefix}-warehouse`, entrypoint: "MaintenanceEntrypoint" },
      ]);
      expect(edge.vpc_services).toBeUndefined();
      expect(edge.vars.GC_ENGINE_URL).toBe("https://account-maintenance.invalid");
      expect(edge.workflows).toContainEqual({
        binding: "GC_WORKFLOW",
        name: `${site.prefix}-gc`,
        class_name: "CollectionWorkflow",
      });
      expect(edge.triggers.crons).toEqual(["* * * * *", "17 18 * * *"]);
      expect(edge.vars.ACCOUNT_MAINTENANCE_FROZEN).toBeUndefined();
    });
  });

  it("凍結の環境変数は両Workerの変数に反映され、値1と0だけを受け付ける", () => {
    withWorkspace((dir) => {
      const frozen = generate(dir, { SHIROKUMA_GC_INTERNAL: "1", ACCOUNT_MAINTENANCE_FROZEN: "1" });
      expect(frozen.edge.vars.ACCOUNT_MAINTENANCE_FROZEN).toBe("1");
      expect(frozen.warehouse.vars.ACCOUNT_MAINTENANCE_FROZEN).toBe("1");
      const unfrozen = generate(dir, { SHIROKUMA_GC_INTERNAL: "1", ACCOUNT_MAINTENANCE_FROZEN: "0" });
      expect(unfrozen.edge.vars.ACCOUNT_MAINTENANCE_FROZEN).toBe("0");
      expect(unfrozen.warehouse.vars.ACCOUNT_MAINTENANCE_FROZEN).toBe("0");
      expect(() => generate(dir, { ACCOUNT_MAINTENANCE_FROZEN: "true" })).toThrow();
    });
  });

  it("旧HTTPS・VPCの経路は明示した移行用として残り、内部経路との混在は拒否する", () => {
    withWorkspace((dir) => {
      const https = generate(dir, { SHIROKUMA_GC_ENGINE_URL: "https://maintenance.example.org" });
      expect(https.edge.vars.GC_ENGINE_URL).toBe("https://maintenance.example.org");
      expect(https.edge.services).toBeUndefined();
      expect(https.edge.vpc_services).toBeUndefined();
      expect(https.edge.workflows.some((w: { binding: string }) => w.binding === "GC_WORKFLOW")).toBe(true);

      const id = "11111111-1111-4111-8111-111111111111";
      const vpc = generate(dir, {
        SHIROKUMA_GC_ENGINE_URL: "http://127.0.0.1:18775",
        SHIROKUMA_GC_VPC_SERVICE_ID: id,
      });
      expect(vpc.edge.vpc_services).toEqual([{ binding: "GC_SERVICE", service_id: id }]);
      expect(vpc.edge.services).toBeUndefined();
      expect(vpc.edge.vars.GC_ENGINE_URL).toBe("http://127.0.0.1:18775");

      expect(() =>
        generate(dir, { SHIROKUMA_GC_INTERNAL: "1", SHIROKUMA_GC_ENGINE_URL: "https://maintenance.example.org" }),
      ).toThrow();
      expect(() =>
        generate(dir, { SHIROKUMA_GC_INTERNAL: "1", SHIROKUMA_GC_VPC_SERVICE_ID: id }),
      ).toThrow();
      expect(() => generate(dir, { SHIROKUMA_GC_INTERNAL: "true" })).toThrow();
    });
  });
});
