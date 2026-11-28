import { describe, expect, it } from "vitest";
import { app } from "../src/app";

describe("edge", () => {
  it("healthz が ok を返す", async () => {
    const res = await app.request("/healthz");
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ status: "ok", service: "shirokumalh-edge" });
  });
});
