import { afterEach, it, expect, vi } from "vitest";
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { split } from "../src/sql";
import { transfer } from "../src/transfer";

const ticket = (name: string, overwrite = false) =>
  Response.json({
    transfer: {
      method: "GET",
      name,
      overwrite,
      url: "https://storage.test/dir/" + name + "?X-Amz-Expires=900&X-Amz-Signature=example",
    },
  });
afterEach(() => vi.unstubAllGlobals());

it("quoted and bare file URLs remain separate statements", () => {
  const sql = ["PUT file:///tmp/file @a", "GET @a/file file:///tmp/out/", "GET @a/'a b' 'file:///a b/'"];
  expect(split(sql.join("; ") + ";").statements).toEqual(sql);
});

it("ignores file instructions unrelated to the supplied SQL and rejects overwrite changes", async () => {
  const fetch = vi.fn();
  vi.stubGlobal("fetch", fetch);
  for (const sql of ["SELECT 1", "GET @s/source file:///tmp/out", "PUT file:///tmp/other @s"]) {
    await expect(transfer(ticket("other"), sql)).rejects.toThrow();
  }
  await expect(transfer(ticket("file", true), "GET @s/file file:///tmp/")).rejects.toThrow();
  expect(fetch).not.toHaveBeenCalled();
});

it("a failed GET removes its temporary file and keeps the old destination", async () => {
  const dir = mkdtempSync(join(tmpdir(), "stage-download-"));
  try {
    writeFileSync(join(dir, "file"), "old");
    const sql = "GET @s/file file://" + dir + "/ OVERWRITE=TRUE";
    const fetch = vi.fn(async () => new Response("part", { headers: { "content-length": "12" } }));
    vi.stubGlobal("fetch", fetch);
    await expect(transfer(ticket("file", true), sql)).rejects.toThrow(/GET/);
    expect(readdirSync(dir)).toEqual(["file"]);
    expect(readFileSync(join(dir, "file"), "utf8")).toBe("old");
    fetch.mockImplementation(async () => new Response("complete"));
    await transfer(ticket("file", true), sql);
    expect(readFileSync(join(dir, "file"), "utf8")).toBe("complete");
    expect(fetch).toHaveBeenCalledWith(expect.any(URL), {
      method: "GET",
      headers: { "accept-encoding": "identity" },
      redirect: "error",
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

it.each([
  ["@s/'dir/file.csv'", "file.csv"],
  ["@s/root/'sub dir/a''b.csv'", "a'b.csv"],
  ["@s/dir/'a b.csv'", "a b.csv"],
])("GET decodes the stage path before selecting the local file for %s", async (stage, name) => {
  const dir = mkdtempSync(join(tmpdir(), "stage-download-"));
  try {
    const fetch = vi.fn(async () => new Response("data"));
    vi.stubGlobal("fetch", fetch);
    const sql = "GET " + stage + " file://" + dir + "/";
    await expect(transfer(ticket("wrong.csv"), sql)).rejects.toThrow();
    expect(fetch).not.toHaveBeenCalled();
    await transfer(ticket(name), sql);
    expect(readdirSync(dir)).toEqual([name]);
    expect(readFileSync(join(dir, name), "utf8")).toBe("data");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
