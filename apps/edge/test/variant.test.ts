import { expect, it } from "vitest";
import type { AuditEvent } from "../src/audit";
import { uuid7 } from "../src/core/wasm";
import { type HarnessOptions, Harness, standardSetup } from "./harness";

async function fixture() {
  const audit: AuditEvent[] = [];
  const prepared: string[] = [];
  const options: HarnessOptions = {
    audit: async entries => {
      audit.push(...entries);
      return { ok: null };
    },
    insert: {
      insertStep: async (_wh, req) => {
        if (req.stage === "inspect") {
          return JSON.stringify({
            ...req,
            schema_id: 0,
            snapshot_id: null,
            table_uuid: "variant-fixture",
            prefixes: ["variant/data"],
          });
        }
        if (req.stage === "prepare") {
          prepared.push(JSON.parse(req.request).sql);
          const marker = "shirokuma.op." + req.operation.replaceAll("-", "") + ".0";
          return JSON.stringify({
            rows: "1",
            body: JSON.stringify({
              updates: [{
                snapshot: {
                  "snapshot-id": 7,
                  "schema-id": 0,
                  "timestamp-ms": 1700000000000,
                  summary: { [marker]: "insert", "added-files-size": "128" },
                },
              }],
            }),
          });
        }
        return '{"kind":"committed","version":{"table_uuid":"variant-fixture","schema_id":0,"snapshot_id":7}}';
      },
      reconcileData: async () => {
        throw new Error("Unexpected retry");
      },
    },
  };
  const h = new Harness(options);
  const { admin } = await standardSetup(h);
  await h.ok(admin, "CREATE TABLE sales.raw.events (id NUMBER, payload VARIANT)");
  const described = await h.ok(admin, "DESCRIBE TABLE sales.raw.events");
  const object_id = described.headers.get("x-shirokuma-object-id");
  expect(object_id).toMatch(/^[0-9a-f]{32}$/);
  const upload = (payload: string, operation_id = uuid7()) => {
    const body = {
      operation_id,
      object_id,
      table: ["SALES", "RAW", "EVENTS"],
      columns: ["ID", "PAYLOAD"],
      rows: [["1", payload]],
    };
    return h.app.request("/v1/uploads", {
      method: "POST",
      headers: { authorization: "Bearer " + admin, "content-type": "application/json" },
      body: JSON.stringify(body),
    });
  };
  return { admin, audit, upload, prepared };
}

it("uploads JSON values into a VARIANT column with exact numbers and no audit leakage", async () => {
  const { audit, upload, prepared } = await fixture();
  const direct = '{"user":{"name":"Ada"},"n":9007199254740993}';
  const escaped = '{"text":"a\\\\b\'c"}';
  for (const payload of [direct, escaped]) {
    const response = await upload(payload);
    expect(response.status).toBe(200);
    const result = await response.json();
    expect(result).toMatchObject({ rows: 1 });
  }
  expect(prepared).toHaveLength(2);
  expect(prepared[0]).toMatch(/INSERT INTO "SALES"\."RAW"\."EVENTS" \("ID", "PAYLOAD"\) VALUES/);
  expect(prepared[0]).toContain("Ada");
  // Quotes and backslashes are carried as bytes so SQL re-serialization cannot change them.
  expect(prepared[1]).toContain("CAST(decode(");
  const trace = JSON.stringify(audit);
  expect(trace).not.toContain("9007199254740993");
  expect(trace).not.toContain("Ada");
  expect(trace).not.toContain("a\\\\b");
});
