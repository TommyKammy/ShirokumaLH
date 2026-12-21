import { expect, it } from "vitest";
import type { AuditEvent } from "../src/audit";
import { uuid7 } from "../src/core/wasm";
import { type HarnessOptions, Harness, deferred, errorCode, standardSetup } from "./harness";

async function fixture() {
  const audit: AuditEvent[] = [];
  const prepared: string[] = [];
  let sends = 0;
  const options: HarnessOptions = {
    audit: async entries => { audit.push(...entries); return { ok: null }; },
    insert: {
      insertStep: async (_wh, req) => {
        if (req.stage === "inspect") return JSON.stringify({ ...req, schema_id: 0, snapshot_id: null,
          table_uuid: "fixture", prefixes: ["fixture/data"] });
        if (req.stage === "prepare") {
          prepared.push(JSON.parse(req.request).sql);
          const marker = "shirokuma.op." + req.operation.replaceAll("-", "") + ".0";
          return JSON.stringify({ rows: "1", body: JSON.stringify({ updates: [{ snapshot: {
            "snapshot-id": 42, "schema-id": 0, "timestamp-ms": 1700000000000, summary: { [marker]: "insert", "added-files-size": "512" },
          } }] }) });
        }
        sends++;
        return '{"kind":"committed","version":{"table_uuid":"fixture","schema_id":0,"snapshot_id":42}}';
      },
      reconcileData: async () => { throw new Error("Unexpected retry"); },
    },
  };
  const h = new Harness(options);
  const { admin, alice } = await standardSetup(h);
  const describe = async () => (await h.ok(admin, "DESCRIBE TABLE sales.raw.orders")).headers.get("x-shirokuma-object-id");
  const object_id = await describe();
  expect(object_id).toMatch(/^[0-9a-f]{32}$/);
  const body = { operation_id: uuid7(), object_id, table: ["SALES", "RAW", "ORDERS"], columns: ["ID", "REGION"], rows: [["1", "PRIVATE"]] };
  const upload = (extra: object = {}, token = admin) => h.app.request("/v1/uploads", {
    method: "POST", headers: { authorization: "Bearer " + token, "content-type": "application/json" },
    body: JSON.stringify({ ...body, ...extra }),
  });
  return { h, admin, alice, audit, body, upload, describe, prepared, sends: () => sends };
}

it("照会した表にだけ取り込み、同じ操作IDを再送しても再起動後も1回だけ書く", async () => {
  const { h, admin, alice, body, upload, audit, prepared, sends } = await fixture();
  expect(await errorCode(await upload({}, alice))).toBe("INSUFFICIENT_PRIVILEGES");
  expect(sends()).toBe(0);
  for (let i = 0; i < 2; i++) {
    const response = await upload();
    expect(await response.json()).toEqual({ object_id: body.object_id, operation_id: body.operation_id, rows: 1 });
    h.restartAccount();
  }
  expect(prepared).toHaveLength(1);
  expect(sends()).toBe(1);
  expect(audit.filter(e => e.event_type === "UPLOAD").map(e => [e.route, e.user_name, e.execution_status]))
    .toEqual([["WEB", "ALICE", "FAIL"], ["WEB", "ADMIN", "SUCCESS"], ["WEB", "ADMIN", "SUCCESS"]]);
  expect(audit.at(-1)).toMatchObject({ operation_id: body.operation_id, object_name: body.object_id, query_text: "" });
  expect(JSON.stringify(audit)).not.toContain("PRIVATE");
  for (const extra of [{ rows: [["1","different"]] }, { object_id: "f".repeat(32) }]) {
    expect(await errorCode(await upload(extra))).toBe("OPERATION_ID_CONFLICT");
  }
  const replay = await h.app.request("/v1/sql", { method: "POST", headers: { authorization: "Bearer " + admin },
    body: JSON.stringify({ sql: 'INSERT INTO "SALES"."RAW"."ORDERS" ("ID","REGION") VALUES (\'1\',\'PRIVATE\')', operation_id: body.operation_id }) });
  expect(await errorCode(replay)).toBe("OPERATION_ID_CONFLICT");
});

it("物理表の検査中に同名の別表に変わっても台帳に登録しない", async () => {
  const { h, admin, upload, body, describe, sends, prepared } = await fixture();
  const inspected = deferred(), resume = deferred();
  const physical = h.account["physical"];
  const original = physical.insertStep!;
  physical.insertStep = async (...args) => {
    const pin = await original(...args);
    if (args[1].stage === "inspect") { inspected.resolve(); await resume.promise; }
    return pin;
  };
  const waiting = upload();
  await inspected.promise;
  await h.ok(admin, "DROP TABLE sales.raw.orders");
  await h.ok(admin, "CREATE TABLE sales.raw.orders (id NUMBER, region VARCHAR)");
  expect(await describe()).not.toBe(body.object_id);
  resume.resolve();
  expect(await errorCode(await waiting)).toBe("CATALOG_VERSION_CHANGED");
  expect(await errorCode(await upload())).toBe("CATALOG_VERSION_CHANGED");
  expect(h.log.entries.some(e => e.type === "admit_upload")).toBe(false);
  expect(prepared).toEqual([]);
  expect(sends()).toBe(0);
});

it("不正な操作ID、列・行、数値やサイズ超過は一括で拒否する", async () => {
  const { upload, prepared, sends } = await fixture();
  for (const bad of [
    { operation_id: "invalid" }, { object_id: "" }, { table: ["ORDERS"] },
    { columns: ["ID", "ID"] }, { rows: [] }, { rows: [[]] }, { rows: [[Number.MAX_SAFE_INTEGER + 1, null]] },
    { rows: [[1, "text"]] }, { rows: [["1", {}]] }, { rows: Array(1001).fill(["1", "x"]) }, { rows: [["1", "x".repeat(256 * 1024)]] },
  ]) expect(await errorCode(await upload(bad))).toBe("INVALID_PARAMETER_VALUE");
  expect(prepared).toEqual([]);
  expect(sends()).toBe(0);
});
