import { expect, it } from "vitest";
import { edgeError, uuid7 } from "../src/core/wasm";
import { Harness, standardSetup } from "./harness";

function withOp(h: Harness, token: string, sql: string, operation_id: string) {
  return h.app.request("/v1/sql", {
    method: "POST",
    headers: { authorization: "Bearer " + token },
    body: JSON.stringify({ sql, operation_id }),
  });
}

it("resending a failed CREATE STREAM returns its failure after replay, never INTERNAL_ERROR", async () => {
  const h = new Harness();
  const { admin } = await standardSetup(h);
  const physical = h.account["physical"];
  physical.streamSource = async () => {
    throw edgeError("CATALOG_VERSION_CHANGED", "source changed");
  };
  const operation = uuid7();
  const sql = "CREATE STREAM sales.raw.s ON TABLE sales.raw.orders";
  const first = await withOp(h, admin, sql, operation);
  expect(first.status).toBe(409);
  expect(await first.json()).toMatchObject({
    code: "CATALOG_VERSION_CHANGED",
    message: "source changed",
  });

  h.restartAccount();
  const restarted = h.account["physical"];
  restarted.streamSource = async () => {
    throw edgeError("CATALOG_VERSION_CHANGED", "source changed");
  };
  const again = await withOp(h, admin, sql, operation);
  expect(again.status).toBe(409);
  expect(await again.json()).toMatchObject({
    code: "CATALOG_VERSION_CHANGED",
    message: "source changed",
  });

  // The abandoned pending name is free for a new operation.
  restarted.streamSource = async () => ({
    table_uuid: "00000000-0000-0000-0000-000000000001",
    snapshot_id: "1",
    schema_id: 0,
  });
  const created = await withOp(h, admin, sql, uuid7());
  expect(created.status).toBe(200);

  // The failed operation ID keeps returning the original failure.
  const replay = await withOp(h, admin, sql, operation);
  expect(replay.status).toBe(409);
  expect(await replay.json()).toMatchObject({
    code: "CATALOG_VERSION_CHANGED",
    message: "source changed",
  });
});
