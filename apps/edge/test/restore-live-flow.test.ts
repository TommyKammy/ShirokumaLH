// Stage 3B-04 isolated real-transfer regression tests for the live verifier's
// pure boundary helpers. The live script itself requires the dedicated stack
// at localhost:28181/28333 and the parallel 3B-04 catalog module.
import { describe, expect, it } from "vitest";
import {
  assertCatalogMapping,
  ISOLATED_CATALOG_URI,
  ISOLATED_LAKEKEEPER_ORIGIN,
  ISOLATED_S3_ENDPOINT,
  makeWarehouseName,
  reportFailed,
  sha256Hex,
  stageKeyFromUploadUrl,
} from "../../../scripts/stage3b-restore-verify.mjs";

const UUID_A = "11111111-1111-4111-8111-111111111111";
const UUID_B = "22222222-2222-4222-8222-222222222222";

function mappingFor(bucket: string) {
  return {
    bucket,
    tables: {
      "DB_S/tables/T": `s3://${bucket}/DB_S/tables/T/metadata/00000.metadata.json`,
    },
    uuids: { [UUID_A]: UUID_B },
  };
}

describe("3B-04 isolated live verifier boundaries", () => {
  it("uses only the isolated Lakekeeper catalog and SeaweedFS endpoints", () => {
    expect(ISOLATED_LAKEKEEPER_ORIGIN).toBe("http://localhost:28181");
    expect(ISOLATED_CATALOG_URI).toBe("http://localhost:28181/catalog");
    expect(ISOLATED_S3_ENDPOINT).toBe("http://localhost:28333");
  });

  it("generates unique dedicated lh3b warehouse and stage bucket names", () => {
    const names = new Set<string>();
    for (const target of ["native", "workers"] as const) {
      for (const role of ["source", "destination", "third", "stage-source", "stage-destination", "stage-third"]) {
        const name = makeWarehouseName(target, role);
        expect(name).toMatch(/^lh3b-[a-z0-9-]+$/);
        expect(name.length).toBeLessThanOrEqual(63);
        expect(names.has(name)).toBe(false);
        names.add(name);
      }
    }
    expect(makeWarehouseName("native", "source", "fixed1234")).toBe("lh3b-native-source-fixed1234");
    expect(() => makeWarehouseName("workers", "Bad_Role")).toThrow(/invalid role/);
    expect(() => makeWarehouseName("native", "source", "BAD SALt")).toThrow(/invalid salt/);
  });

  it("extracts stage keys only from the isolated endpoint and expected bucket", () => {
    const bucket = "lh3b-native-stage-source-fixed1234";
    expect(
      stageKeyFromUploadUrl(
        `http://localhost:28333/${bucket}/stages/${encodeURIComponent("in/data.csv")}?X-Amz-Signature=test`,
        bucket,
      ),
    ).toBe("stages/in/data.csv");
    expect(() =>
      stageKeyFromUploadUrl(`http://localhost:8333/${bucket}/stages/in/data.csv`, bucket),
    ).toThrow(/isolated S3 endpoint/);
    expect(() =>
      stageKeyFromUploadUrl(`http://localhost:28333/other-bucket/stages/in/data.csv`, bucket),
    ).toThrow(/bucket mismatch/);
    expect(() =>
      stageKeyFromUploadUrl(`http://localhost:28333/${bucket}/stages/%2e%2e%2fescape.csv`, bucket),
    ).toThrow(/unsafe stage object key/);
  });

  it("accepts the real catalog mapping shape and rejects invalid mappings", () => {
    const bucket = "lh3b-workers-destination-fixed1234";
    const mapping = mappingFor(bucket);
    expect(assertCatalogMapping(mapping, bucket)).toEqual(mapping);
    expect(() => assertCatalogMapping(mapping, "lh3b-workers-third-fixed1234")).toThrow(
      /bucket mismatch/,
    );
    expect(() =>
      assertCatalogMapping({ ...mapping, tables: {}, uuids: {} }, bucket),
    ).toThrow(/mapping counts/);
    expect(() =>
      assertCatalogMapping(
        { ...mapping, tables: { "bad/table": mapping.tables["DB_S/tables/T"] } },
        bucket,
      ),
    ).toThrow(/invalid physical table key/);
    expect(() =>
      assertCatalogMapping({ ...mapping, uuids: { [UUID_A]: UUID_A } }, bucket),
    ).toThrow(/invalid physical UUID mapping/);
    expect(() =>
      assertCatalogMapping(
        { ...mapping, uuids: { ...mapping.uuids, [UUID_B]: "33333333-3333-4333-8333-333333333333" } },
        bucket,
      ),
    ).toThrow(/mapping counts/);
    expect(sha256Hex("abc")).toBe(
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    );
  });

  it("does not treat gaps as success when deciding the process exit", () => {
    expect(reportFailed({ failures: [], gaps: [] })).toBe(false);
    expect(reportFailed({ failures: [{ check: "x" }], gaps: [] })).toBe(true);
    expect(reportFailed({ failures: [], gaps: [{ check: "physical gap" }] })).toBe(true);
  });
});
