// CI が段階1Bの専用契約と段階2の主要経路を網羅し、依存ジョブの失敗・取消・skipを
// 既存の contracts 集約で失敗にすることを確認する（段階2出口レビュー R-07）。
import { spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach, describe, expect, it } from "vitest";

const root = fileURLToPath(new URL("../..", import.meta.url));
const workflow = readFileSync(join(root, ".github/workflows/ci.yml"), "utf8");

function jobBlock(id: string): string {
  const lines = workflow.split("\n");
  const start = lines.findIndex((line) => line === `  ${id}:`);
  if (start < 0) throw new Error(`missing job: ${id}`);
  let end = lines.length;
  for (let i = start + 1; i < lines.length; i++) {
    if (/^ {2}[A-Za-z0-9_-]+:\s*$/.test(lines[i] ?? "")) {
      end = i;
      break;
    }
  }
  return lines.slice(start, end).join("\n");
}

function stepsOf(job: string): string[] {
  const result: string[] = [];
  let current: string[] | undefined;
  for (const line of job.split("\n")) {
    if (/^ {6}- /.test(line)) {
      if (current) result.push(current.join("\n"));
      current = [line];
    } else if (current) {
      current.push(line);
    }
  }
  if (current) result.push(current.join("\n"));
  return result;
}

function envValue(step: string, key: string): string | undefined {
  const match = step.match(new RegExp(`^\\s+${key}:\\s*"?([^"\\n]+?)"?\\s*$`, "m"));
  return match?.[1];
}

function singleRun(step: string): string | undefined {
  const match = step.match(/^\s+run:\s+([^|\n].*)$/m);
  return match?.[1]?.trim();
}

function expectArtifactReuse(job: string): void {
  expect(job).toMatch(/^    needs: \[rust, typescript\]$/m);
  expect(job).toContain('SHIROKUMA_GC_PREBUILT: "1"');
  expect(job).toMatch(/name: shirokuma-server-debug\n\s+path: target\/debug/);
  expect(job).toMatch(/name: core-wasm\n\s+path: apps\/edge\/wasm/);
  expect(job).toContain("chmod +x target/debug/shirokuma-server");
  expect(job).toContain("deploy/native/up.sh");
  expect(job).toContain("pnpm --dir apps/edge build:node");
  expect(job).not.toContain("build-core.sh");
  expect(job).not.toContain("cargo build");
  expect(job).not.toContain("ai-contracts.sh");
  for (const step of stepsOf(job)) {
    expect(step).not.toMatch(/^\s+(if|continue-on-error):/m);
  }
}

function multilineRun(job: string, stepName: string): string {
  const lines = job.split("\n");
  const stepStart = lines.findIndex((line) => line.includes(`name: ${stepName}`));
  if (stepStart < 0) throw new Error(`missing step: ${stepName}`);
  const runStart = lines.findIndex((line, index) => index > stepStart && /^\s+run:\s*\|\s*$/.test(line));
  if (runStart < 0) throw new Error(`missing multiline run: ${stepName}`);
  const indent = (lines[runStart]?.match(/^(\s*)/)?.[1] ?? "").length;
  const out: string[] = [];
  for (let i = runStart + 1; i < lines.length; i++) {
    const line = lines[i] ?? "";
    if (line.trim() !== "") {
      const lineIndent = (line.match(/^(\s*)/)?.[1] ?? "").length;
      if (lineIndent <= indent) break;
    }
    out.push(line.slice(Math.min(indent + 2, line.length)));
  }
  return out.join("\n");
}

describe("CIの契約網羅と集約判定（R-07）", () => {
  it("gc系ジョブが専用契約を順に実行する", () => {
    const job = jobBlock("contracts-gc");
    expectArtifactReuse(job);
    const suites = stepsOf(job)
      .map((step) => ({ suite: envValue(step, "LH_TEST"), run: singleRun(step) }))
      .filter((entry): entry is { suite: string; run: string | undefined } => entry.suite !== undefined);
    expect(Object.fromEntries(suites.map((entry) => [entry.suite, entry.run]))).toEqual({
      routines: "bash scripts/gc-contracts.sh",
      clone: "bash scripts/gc-contracts.sh",
      merge: "bash scripts/gc-contracts.sh",
      metadata: "bash scripts/gc-contracts.sh",
      gc: "bash scripts/gc-contracts.sh",
    });
    expect(suites).toHaveLength(5);
  });

  it("stage系ジョブが通常stage・ingest・copyを順に実行する", () => {
    const job = jobBlock("contracts-stage");
    expectArtifactReuse(job);
    const runs = stepsOf(job)
      .map((step) => {
        const run = singleRun(step);
        const suite =
          envValue(step, "LH_TEST") ??
          (run?.includes("scripts/stage-contracts.sh") ? "stage" : undefined);
        return { suite, run };
      })
      .filter((entry): entry is { suite: string; run: string | undefined } => entry.suite !== undefined);
    expect(Object.fromEntries(runs.map((entry) => [entry.suite, entry.run]))).toEqual({
      stage: "bash scripts/stage-contracts.sh",
      ingest: "bash scripts/stage-contracts.sh",
      copy: "bash scripts/stage-contracts.sh",
    });
    expect(runs).toHaveLength(3);
  });

  it("既存の契約実行を維持し、重複やsf1実行を追加しない", () => {
    const automation = jobBlock("contracts-automation");
    for (const suite of ["stream", "task", "resource-monitor", "ml"]) {
      expect(automation).toMatch(new RegExp(`LH_TEST: ${suite}\\b`));
    }
    expect(automation).toContain("bash scripts/ai-sql-contracts.sh");
    const base = jobBlock("contracts-base");
    expect(base).toContain("SHIROKUMA_CONTRACT_SUITE: base");
    expect(base).toContain("scripts/contracts.sh");
    expect(base).toContain("bash scripts/assistant-contracts.sh");
    expect(jobBlock("typescript")).toContain("bash scripts/ai-contracts.sh");
    expect(workflow.match(/bash scripts\/ai-contracts\.sh/g)).toHaveLength(1);

    const suites = [...workflow.matchAll(/^\s+LH_TEST:\s*"?([A-Za-z0-9-]+)"?/gm)].map((match) => match[1]);
    for (const suite of ["routines", "clone", "merge", "metadata", "gc", "ingest", "copy"]) {
      expect(suites.filter((value) => value === suite)).toHaveLength(1);
    }
    expect(suites).not.toContain("sf1");
  });

  it("contracts集約が4依存ジョブの失敗・取消・skip・未設定を失敗にする", () => {
    const job = jobBlock("contracts");
    expect(job).toMatch(/^    needs: \[contracts-base, contracts-automation, contracts-gc, contracts-stage\]$/m);
    expect(job).toMatch(/^    if: \$\{\{ always\(\) \}\}$/m);
    for (const name of ["contracts-base", "contracts-automation", "contracts-gc", "contracts-stage"]) {
      expect(job).toContain(`needs['${name}'].result`);
    }
    const script = multilineRun(job, "依存ジョブの結果を確認");
    const keys = ["BASE_RESULT", "AUTOMATION_RESULT", "GC_RESULT", "STAGE_RESULT"] as const;
    const run = (values: Partial<Record<(typeof keys)[number], string>>) => {
      const env: NodeJS.ProcessEnv = { ...process.env };
      for (const key of keys) delete env[key];
      for (const [key, value] of Object.entries(values)) env[key] = value;
      return spawnSync("bash", ["-c", script], { encoding: "utf8", env }).status;
    };
    const allSuccess = Object.fromEntries(keys.map((key) => [key, "success"])) as Record<
      (typeof keys)[number],
      string
    >;
    expect(run(allSuccess)).toBe(0);
    for (const key of keys) {
      for (const bad of ["failure", "cancelled", "skipped", ""]) {
        expect(run({ ...allSuccess, [key]: bad }), `${key}=${bad}`).not.toBe(0);
      }
      const missing: Partial<Record<(typeof keys)[number], string>> = { ...allSuccess };
      delete missing[key];
      expect(run(missing), `${key} unset`).not.toBe(0);
    }
  });
});

describe("stage-contracts.sh の SHIROKUMA_GC_PREBUILT（R-07）", () => {
  const tempDirs: string[] = [];
  afterEach(() => {
    for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
  });

  type Artifacts = { server: "ok" | "noexec" | "missing"; core: boolean; node: boolean };

  function setup(artifacts: Artifacts): { dir: string; log: string } {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-stage-ci-"));
    tempDirs.push(dir);
    for (const path of ["scripts", "deploy/native", "bin", "apps/edge/scripts", "apps/edge/wasm", "apps/edge/dist", "target/debug"]) {
      mkdirSync(join(dir, path), { recursive: true });
    }
    copyFileSync(join(root, "scripts/stage-contracts.sh"), join(dir, "scripts/stage-contracts.sh"));
    copyFileSync(join(root, "deploy/native/env.sh"), join(dir, "deploy/native/env.sh"));
    const log = join(dir, "calls.log");
    writeFileSync(log, "");
    const stub = (path: string, body: string) => {
      writeFileSync(path, `#!/usr/bin/env bash\n${body}\n`);
      chmodSync(path, 0o755);
    };
    stub(join(dir, "bin/pnpm"), 'printf "pnpm %s\\n" "$*" >> "$TEST_LOG"');
    stub(join(dir, "bin/cargo"), 'printf "cargo %s\\n" "$*" >> "$TEST_LOG"');
    stub(join(dir, "bin/curl"), "exit 0");
    stub(join(dir, "apps/edge/scripts/build-core.sh"), 'printf "build-core\\n" >> "$TEST_LOG"');
    if (artifacts.server !== "missing") {
      writeFileSync(join(dir, "target/debug/shirokuma-server"), "#!/usr/bin/env bash\nexit 0\n");
      chmodSync(join(dir, "target/debug/shirokuma-server"), artifacts.server === "ok" ? 0o755 : 0o644);
    }
    if (artifacts.core) writeFileSync(join(dir, "apps/edge/wasm/core.wasm"), "wasm");
    if (artifacts.node) writeFileSync(join(dir, "apps/edge/dist/node-server.mjs"), "node");
    return { dir, log };
  }

  function runScript(dir: string, log: string, prebuilt: string | undefined, lhTest?: string) {
    const env: NodeJS.ProcessEnv = { ...process.env };
    delete env.LH_TEST;
    delete env.SHIROKUMA_GC_PREBUILT;
    if (prebuilt !== undefined) env.SHIROKUMA_GC_PREBUILT = prebuilt;
    if (lhTest !== undefined) env.LH_TEST = lhTest;
    env.TEST_LOG = log;
    env.PATH = `${join(dir, "bin")}:${process.env.PATH ?? ""}`;
    const result = spawnSync("bash", [join(dir, "scripts/stage-contracts.sh")], { env, encoding: "utf8" });
    return { result, calls: readFileSync(log, "utf8") };
  }

  it("不正なSHIROKUMA_GC_PREBUILT値を拒否する", () => {
    const { dir, log } = setup({ server: "ok", core: true, node: true });
    for (const value of ["2", "yes", "true"]) {
      const { result, calls } = runScript(dir, log, value);
      expect(result.status, value).toBe(2);
      expect(result.stderr).toContain("NG: invalid SHIROKUMA_GC_PREBUILT");
      expect(calls).toBe("");
    }
  });

  it("prebuilt=1で必須成果物の欠落・実行不可を拒否する", () => {
    const cases: Array<[string, Artifacts]> = [
      ["server missing", { server: "missing", core: true, node: true }],
      ["server not executable", { server: "noexec", core: true, node: true }],
      ["core missing", { server: "ok", core: false, node: true }],
      ["node server missing", { server: "ok", core: true, node: false }],
    ];
    for (const [label, artifacts] of cases) {
      const { dir, log } = setup(artifacts);
      const { result, calls } = runScript(dir, log, "1");
      expect(result.status, label).toBe(1);
      expect(result.stderr, label).toContain("NG: SHIROKUMA_GC_PREBUILT=1 requires");
      expect(calls, label).toBe("");
    }
  });

  it("prebuilt=1は共通ビルドを省略しCLIビルドは維持する", () => {
    const { dir, log } = setup({ server: "ok", core: true, node: true });
    const { result, calls } = runScript(dir, log, "1");
    const callsList = calls.trim().split("\n").filter(Boolean);
    expect(callsList).toContain("pnpm --dir apps/cli build");
    expect(callsList.some((line) => line.includes("build:node"))).toBe(false);
    expect(callsList).not.toContain("build-core");
    expect(callsList.some((line) => line.startsWith("cargo "))).toBe(false);
    expect(result.status).not.toBe(0);
  });

  it("prebuilt=1はingestでもサーバービルドを省略する", () => {
    const { dir, log } = setup({ server: "ok", core: true, node: true });
    const { result, calls } = runScript(dir, log, "1", "ingest");
    const callsList = calls.trim().split("\n").filter(Boolean);
    expect(callsList).toContain("pnpm --dir apps/cli build");
    expect(callsList.some((line) => line.startsWith("cargo "))).toBe(false);
    expect(result.status).not.toBe(0);
  });

  it("通常モードはcore・Node版・CLIのビルドを維持する", () => {
    const { dir, log } = setup({ server: "ok", core: true, node: true });
    const { result, calls } = runScript(dir, log, undefined);
    const callsList = calls.trim().split("\n").filter(Boolean);
    expect(callsList).toContain("build-core");
    expect(callsList).toContain("pnpm --dir apps/edge build:node");
    expect(callsList).toContain("pnpm --dir apps/cli build");
    expect(result.status).not.toBe(0);
  });
});
