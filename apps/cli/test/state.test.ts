import { chmodSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it } from "vitest";
import { State } from "../src/state";

const origin = "https://db.test";
const home = mkdtempSync(join(tmpdir(), "lh-cli-"));
afterEach(() => rmSync(home, { recursive: true, force: true }));

it("実行条件や SQL を記録せず、ログアウト・再起動後にも取り違えを止める", () => {
  const a = new State(origin, home);
  a.save("first-bearer", Date.now() + 60_000);
  expect(a.token()).toBe("first-bearer");
  a.remember("id", "role-secret", "write-secret", false);
  a.clear();
  a.close();
  const file = join(home, readdirSync(home)[0]!);
  expect(statSync(file).mode & 0o777).toBe(0o600);
  expect(readFileSync(file, "utf8")).not.toMatch(/first-bearer|write-secret|role-secret/);
  const b = new State(origin, home);
  expect(b.token()).toBeUndefined();
  expect(() => b.remember("id", "role-secret", "write-secret", true)).not.toThrow();
  expect(() => b.remember("id", "other", "write-secret", true)).toThrow(/OPERATION_ID_CONFLICT/);
  expect(() => b.remember("id", "role-secret", "changed", false)).toThrow(/OPERATION_ID_CONFLICT/);
  expect(() => b.remember("id2", "role-secret", "write-secret", true)).toThrow(/元の操作/);
  b.close();
});

it("同じ接続先は排他し、他の接続先からは資格情報を参照できない", () => {
  const a = new State(origin, home);
  a.save("secret", Date.now() + 60_000);
  expect(() => new State(origin, home)).toThrow(/別の CLI/);
  const b = new State("https://other.test", home);
  expect(b.token()).toBeUndefined();
  b.close();
  a.close();
  const restored = new State(origin, home);
  expect(restored.token()).toBe("secret");
  restored.save("expired", Date.now() - 100);
  expect(restored.token()).toBeUndefined();
  restored.close();
});

it("他人が読める保存先を拒否する", () => {
  const a = new State(origin, home);
  a.close();
  chmodSync(home, 0o755);
  expect(() => new State(origin, home)).toThrow(/0700/);
  chmodSync(home, 0o700);
  chmodSync(join(home, readdirSync(home)[0]!), 0o644);
  expect(() => new State(origin, home)).toThrow(/0600/);
});
