import { describe, expect, it } from "vitest";
import { catalogFromEnv, engineEnv, maxStatements, resourceEnv } from "../src/engine-env";

describe("engine env (plan 06c)", () => {
  const full = {
    SHIROKUMA_CATALOG_URI: "https://catalog.example/v1",
    SHIROKUMA_WAREHOUSE: "acct_bucket",
    SHIROKUMA_CATALOG_TOKEN: "t".repeat(40),
  };

  it("needs all three catalog settings", () => {
    expect(catalogFromEnv(full)).toEqual({ uri: full.SHIROKUMA_CATALOG_URI, warehouse: "acct_bucket", token: "t".repeat(40) });
    const { SHIROKUMA_CATALOG_TOKEN: _token, ...noToken } = full;
    expect(catalogFromEnv(noToken)).toBeNull();
    expect(catalogFromEnv({ ...full, SHIROKUMA_WAREHOUSE: " " })).toBeNull();
    expect(catalogFromEnv({})).toBeNull();
  });

  it("limits memory below the instance and spills to disk", () => {
    expect(resourceEnv("standard-4")).toEqual({
      SHIROKUMA_MEMORY_LIMIT: "8192M",
      SHIROKUMA_SPILL_DIR: "/spill",
      SHIROKUMA_SPILL_LIMIT: "12288M",
      SHIROKUMA_TARGET_PARTITIONS: "4",
      SHIROKUMA_MAX_CONCURRENT_STATEMENTS: "1",
    });
    expect(resourceEnv("standard-4", 3).SHIROKUMA_MAX_CONCURRENT_STATEMENTS).toBe("3");
    expect(resourceEnv("lite")).toMatchObject({ SHIROKUMA_MEMORY_LIMIT: "170M", SHIROKUMA_TARGET_PARTITIONS: "1" });
    expect(resourceEnv("standard-1")).toMatchObject({ SHIROKUMA_MEMORY_LIMIT: "2730M", SHIROKUMA_TARGET_PARTITIONS: "1" });
  });

  it("reads the statement limit, defaulting to one", () => {
    expect(maxStatements(undefined)).toBe(1);
    expect(maxStatements("2")).toBe(2);
    expect(maxStatements("0")).toBe(1);
    expect(maxStatements("1.5")).toBe(1);
    expect(maxStatements("x")).toBe(1);
  });

  it("passes the catalog only when it is configured", () => {
    const without = engineEnv("lite", null);
    expect(without.TMPDIR).toBe("/spill");
    expect(without.SHIROKUMA_CATALOG_URI).toBeUndefined();
    expect(without.SHIROKUMA_CATALOG_TOKEN).toBeUndefined();
    expect(without.SHIROKUMA_LISTEN).toBe("0.0.0.0:8080");
    const withCatalog = engineEnv("standard-4", catalogFromEnv(full));
    expect(withCatalog).toMatchObject({
      TMPDIR: "/spill",
      SHIROKUMA_CATALOG_URI: full.SHIROKUMA_CATALOG_URI,
      SHIROKUMA_WAREHOUSE: "acct_bucket",
      SHIROKUMA_CATALOG_VENDED_CREDENTIALS: "true",
      SHIROKUMA_S3_REGION: "auto",
      SHIROKUMA_MEMORY_LIMIT: "8192M",
    });
  });
});
