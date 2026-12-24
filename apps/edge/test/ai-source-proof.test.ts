import { describe, expect, it } from "vitest";
import { aiSourceProof } from "../src/ai/source-proof";
import type { ResultAuthorization, WarehouseRequest } from "../src/core/types";

const AUTHORIZATION: ResultAuthorization = {
  user_id: "1".repeat(32),
  primary_role_id: "2".repeat(32),
  effective_role_ids: ["2".repeat(32), "3".repeat(32)],
  grants_version: 7,
  object_versions: [["4".repeat(32), 2]],
  time_dependent_policy: false,
};

function baseRequest(overrides: Partial<WarehouseRequest> = {}): WarehouseRequest {
  return {
    sql: 'SELECT "ID", "EMAIL" FROM "DB"."S"."T"',
    bindings: [{
      name: "DB.S.T",
      namespace: "DB",
      table: "T",
      snapshot_id: "123",
      schema_id: 1,
      policies: null,
    }],
    views: [],
    security: { user: "ALICE", role: "ANALYST", roles: ["ANALYST"] },
    operation_id: null,
    child_id: 0,
    result_authorization: AUTHORIZATION,
    result_cache: {
      enabled: true,
      eligible: true,
      tables: [{
        namespace: "DB",
        table: "T",
        table_uuid: "5".repeat(32),
        snapshot_id: "123",
        generation: 4,
      }],
    },
    ...overrides,
  };
}

function badAuthorization(change: (authorization: Record<string, unknown>) => void): WarehouseRequest {
  const authorization = { ...AUTHORIZATION } as unknown as Record<string, unknown>;
  change(authorization);
  return { ...baseRequest(), result_authorization: authorization as unknown as ResultAuthorization };
}

function proofParts(request: WarehouseRequest): unknown[] {
  return [
    request.sql,
    request.result_authorization,
    request.bindings,
    request.views,
    request.security,
    request.result_cache?.tables ?? [],
    request.result_cache?.params ?? {},
    request.result_cache?.database_id ?? null,
    request.result_cache?.schema_id ?? null,
  ];
}

describe("aiSourceProof", () => {
  it("returns the deterministic proof for a plain bound SELECT without volatile execution fields", () => {
    const request = baseRequest();
    const proof = aiSourceProof(request);
    expect(proof).toBe(JSON.stringify(proofParts(request)));
    expect(proof).not.toBeNull();

    const volatile = {
      ...baseRequest(),
      query_id: "01234567-89ab-cdef-0123-456789abcdef",
      query_tag: "tag-that-must-not-matter",
      timeout_ms: 2500,
      queue_timeout_ms: 100,
    };
    expect(aiSourceProof(volatile)).toBe(proof);
    expect(proof).not.toContain("01234567-89ab-cdef-0123-456789abcdef");
    expect(proof).not.toContain("tag-that-must-not-matter");
    expect(proof).not.toContain("timeout_ms");
  });

  it("changes the proof for every bound input and cache field", () => {
    let previous = aiSourceProof(baseRequest());
    expect(previous).not.toBeNull();

    const changedSql = baseRequest({ sql: 'SELECT "ID" FROM "DB"."S"."T"' });
    const changedSqlProof = aiSourceProof(changedSql);
    expect(changedSqlProof).toBe(JSON.stringify(proofParts(changedSql)));
    expect(changedSqlProof).not.toBe(previous);
    previous = changedSqlProof;

    const changedSecurity = baseRequest({
      security: { user: "BOB", role: "ANALYST", roles: ["ANALYST"] },
    });
    const changedSecurityProof = aiSourceProof(changedSecurity);
    expect(changedSecurityProof).toBe(JSON.stringify(proofParts(changedSecurity)));
    expect(changedSecurityProof).not.toBe(previous);
    previous = changedSecurityProof;

    const changedAuthorization = baseRequest({
      result_authorization: { ...AUTHORIZATION, grants_version: AUTHORIZATION.grants_version + 1 },
    });
    const changedAuthorizationProof = aiSourceProof(changedAuthorization);
    expect(changedAuthorizationProof).toBe(JSON.stringify(proofParts(changedAuthorization)));
    expect(changedAuthorizationProof).not.toBe(previous);
    previous = changedAuthorizationProof;

    const changedBindings = baseRequest({ bindings: [] });
    const changedBindingsProof = aiSourceProof(changedBindings);
    expect(changedBindingsProof).toBe(JSON.stringify(proofParts(changedBindings)));
    expect(changedBindingsProof).not.toBe(previous);
    previous = changedBindingsProof;

    const changedViews = baseRequest({
      views: [{
        name: "DB.S.SECURE_CUSTOMERS",
        sql: 'SELECT "ID" FROM "DB"."S"."T"',
        secure: true,
        visible: false,
        bindings: [],
        views: [],
        column_types: [["ID", "NUMBER"]],
        row_access: null,
        row_access_mapping: [],
      }],
    });
    const changedViewsProof = aiSourceProof(changedViews);
    expect(changedViewsProof).toBe(JSON.stringify(proofParts(changedViews)));
    expect(changedViewsProof).not.toBe(previous);
    previous = changedViewsProof;

    const changedTables = baseRequest({
      result_cache: { enabled: true, eligible: true, tables: [] },
    });
    const changedTablesProof = aiSourceProof(changedTables);
    expect(changedTablesProof).toBe(JSON.stringify(proofParts(changedTables)));
    expect(changedTablesProof).not.toBe(previous);
    previous = changedTablesProof;

    const changedParams = baseRequest({
      result_cache: { enabled: true, eligible: true, tables: [], params: { TIMEZONE: "UTC" } },
    });
    const changedParamsProof = aiSourceProof(changedParams);
    expect(changedParamsProof).toBe(JSON.stringify(proofParts(changedParams)));
    expect(changedParamsProof).not.toBe(previous);
    previous = changedParamsProof;

    const changedDatabase = baseRequest({
      result_cache: {
        enabled: true,
        eligible: true,
        tables: [],
        params: { TIMEZONE: "UTC" },
        database_id: "7".repeat(32),
      },
    });
    const changedDatabaseProof = aiSourceProof(changedDatabase);
    expect(changedDatabaseProof).toBe(JSON.stringify(proofParts(changedDatabase)));
    expect(changedDatabaseProof).not.toBe(previous);
    previous = changedDatabaseProof;

    const changedSchema = baseRequest({
      result_cache: {
        enabled: true,
        eligible: true,
        tables: [],
        params: { TIMEZONE: "UTC" },
        database_id: "7".repeat(32),
        schema_id: "8".repeat(32),
      },
    });
    const changedSchemaProof = aiSourceProof(changedSchema);
    expect(changedSchemaProof).toBe(JSON.stringify(proofParts(changedSchema)));
    expect(changedSchemaProof).not.toBe(previous);
  });

  it("works for a normal masked read", () => {
    const request = baseRequest({
      bindings: [{
        name: "DB.S.T",
        namespace: "DB",
        table: "T",
        snapshot_id: "123",
        schema_id: 1,
        policies: {
          row_access: [{ policy: "REGION_FILTER", expression: "REGION = 'EU'" }],
          masks: [{ policy: "MASK_EMAIL", column: 2 }],
        },
      }],
    });
    const proof = aiSourceProof(request);
    expect(proof).toBe(JSON.stringify(proofParts(request)));
  });

  it("works for a secure view", () => {
    const request = baseRequest({
      views: [{
        name: "DB.S.SECURE_CUSTOMERS",
        sql: 'SELECT "ID", "EMAIL" FROM "DB"."S"."T"',
        secure: true,
        visible: false,
        bindings: [{
          name: "DB.S.T",
          namespace: "DB",
          table: "T",
          snapshot_id: "123",
          schema_id: 1,
          policies: null,
        }],
        views: [],
        column_types: [["ID", "NUMBER"], ["EMAIL", "TEXT"]],
        row_access: null,
        row_access_mapping: [],
      }],
    });
    const proof = aiSourceProof(request);
    expect(proof).toBe(JSON.stringify(proofParts(request)));
  });

  it("uses empty cache defaults when result_cache is absent", () => {
    const request = baseRequest();
    delete request.result_cache;
    expect(aiSourceProof(request)).toBe(JSON.stringify(proofParts(request)));
  });

  it("returns null for missing or malformed proof", () => {
    const missing = baseRequest();
    delete missing.result_authorization;
    expect(aiSourceProof(missing)).toBeNull();
    expect(aiSourceProof({
      ...baseRequest(),
      result_authorization: null,
    } as unknown as WarehouseRequest)).toBeNull();
  });

  it("returns null for a time-dependent policy", () => {
    expect(aiSourceProof(baseRequest({
      result_authorization: { ...AUTHORIZATION, time_dependent_policy: true },
    }))).toBeNull();
  });

  it("fails closed when time_dependent_policy or the principal is missing or malformed", () => {
    expect(aiSourceProof(badAuthorization(auth => {
      delete auth.time_dependent_policy;
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.time_dependent_policy = "false";
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      delete auth.user_id;
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.user_id = "";
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      delete auth.primary_role_id;
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.primary_role_id = "";
    }))).toBeNull();
  });

  it("fails closed for invalid grants versions, object versions, or role arrays", () => {
    expect(aiSourceProof(badAuthorization(auth => {
      delete auth.grants_version;
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.grants_version = -1;
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.grants_version = 1.5;
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.object_versions = "bad";
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.object_versions = [["4".repeat(32)]];
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.object_versions = [["", 2]];
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.object_versions = [["4".repeat(32), -1]];
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.effective_role_ids = "bad";
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.effective_role_ids = [];
    }))).toBeNull();
    expect(aiSourceProof(badAuthorization(auth => {
      auth.effective_role_ids = ["2".repeat(32), 3];
    }))).toBeNull();
  });

  it("fails closed when SQL or security is missing or malformed", () => {
    const missingSql = { ...baseRequest() } as unknown as Record<string, unknown>;
    delete missingSql.sql;
    expect(aiSourceProof(missingSql as unknown as WarehouseRequest)).toBeNull();
    expect(aiSourceProof(baseRequest({ sql: "" }))).toBeNull();
    expect(aiSourceProof(baseRequest({ sql: "   " }))).toBeNull();

    const missingSecurity = { ...baseRequest() } as unknown as Record<string, unknown>;
    delete missingSecurity.security;
    expect(aiSourceProof(missingSecurity as unknown as WarehouseRequest)).toBeNull();
    expect(aiSourceProof({
      ...baseRequest(),
      security: null,
    } as unknown as WarehouseRequest)).toBeNull();
    expect(aiSourceProof({
      ...baseRequest(),
      security: {},
    } as unknown as WarehouseRequest)).toBeNull();

    const badSequences = baseRequest();
    const security = { ...badSequences.security } as unknown as Record<string, unknown>;
    security.sequences = { "DB.S.SEQ": -1 };
    badSequences.security = security as unknown as WarehouseRequest["security"];
    expect(aiSourceProof(badSequences)).toBeNull();
  });

  it("returns null for a non-null operation_id", () => {
    expect(aiSourceProof(baseRequest({
      operation_id: "01234567-89ab-cdef-0123-456789abcdef",
    }))).toBeNull();
  });

  it("returns null for saved-result views and system metadata views", () => {
    const saved = baseRequest({
      views: [{
        name: "SHIROKUMA.HISTORY_INTERNAL.RESULT_SCAN_0123456789ABCDEF0123456789ABCDEF",
        metadata: { columns: [], rows: [] },
        sql: "",
        secure: false,
        visible: true,
        bindings: [],
        views: [],
        row_access: null,
        row_access_mapping: [],
      }],
    });
    expect(aiSourceProof(saved)).toBeNull();

    const audit = baseRequest({
      views: [{
        name: "DB.S.AUDIT_ROWS",
        sql: 'SELECT * FROM "DB"."S"."AUDIT_ROWS"',
        secure: false,
        visible: true,
        bindings: [{
          name: "DB.S.AUDIT_ROWS",
          namespace: "__audit__",
          table: "events",
          snapshot_id: null,
          schema_id: null,
          policies: null,
        }],
        views: [],
        row_access: null,
        row_access_mapping: [],
      }],
    });
    expect(aiSourceProof(audit)).toBeNull();

    const metadata = baseRequest({
      views: [{
        name: "DB.INFORMATION_SCHEMA.TABLES",
        metadata: { columns: [], rows: [] },
        sql: "",
        secure: false,
        visible: true,
        bindings: [],
        views: [],
        row_access: null,
        row_access_mapping: [],
      }],
    });
    expect(aiSourceProof(metadata)).toBeNull();

    const nested = baseRequest({
      views: [{
        name: "DB.S.OUTER_VIEW",
        sql: 'SELECT * FROM "DB"."S"."INNER_VIEW"',
        secure: true,
        visible: false,
        bindings: [],
        views: [{
          name: "SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY",
          sql: "",
          secure: false,
          visible: true,
          bindings: [],
          views: [],
          row_access: null,
          row_access_mapping: [],
        }],
        row_access: null,
        row_access_mapping: [],
      }],
    });
    expect(aiSourceProof(nested)).toBeNull();
  });

  it("returns null for stage, stream, and sequence dependencies", () => {
    expect(aiSourceProof(baseRequest({
      stages: [{ name: "__SHIROKUMA_STAGE_0", options: {}, min_columns: 1, sources: [] }],
    }))).toBeNull();
    expect(aiSourceProof(baseRequest({
      streams: [{ name: "DB.S.S", stream_id: "6".repeat(32) }],
    }))).toBeNull();
    expect(aiSourceProof(baseRequest({
      security: { user: "ALICE", role: "ANALYST", roles: ["ANALYST"], sequences: { "DB.S.SEQ": 1 } },
    }))).toBeNull();
  });

  it("allows empty stage, stream, and sequence fields", () => {
    const request = baseRequest({
      stages: [],
      streams: [],
      security: { user: "ALICE", role: "ANALYST", roles: ["ANALYST"], sequences: {} },
    });
    expect(aiSourceProof(request)).toBe(JSON.stringify(proofParts(request)));
  });
});
