import { describe, expect, it } from "vitest";
import { Harness } from "./harness";

describe("edge", () => {
  it("healthz が ok を返す", async () => {
    const res = await new Harness().app.request("/healthz");
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ status: "ok", service: "shirokumalh-edge" });
  });

  it("トークンのないSQLは断る", async () => {
    const res = await new Harness().app.request("/v1/sql", { method: "POST", body: JSON.stringify({ sql: "SELECT 1" }) });
    expect(res.status).toBe(404);
  });
});
