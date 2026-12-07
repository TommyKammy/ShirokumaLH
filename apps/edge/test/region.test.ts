import { describe, expect, it } from "vitest";
import { hint, regionOf } from "../src/region";

describe("Durable Objectsの配置の地域（計画1A-03のステップ5）", () => {
  it("国と拠点から地域を決める（北アメリカは拠点で西部と東部に分ける）", () => {
    expect(regionOf("JP", "NRT")).toBe("apac");
    expect(regionOf("US", "SJC")).toBe("wnam");
    expect(regionOf("US", "IAD")).toBe("enam");
    expect(regionOf("CA", "YVR")).toBe("wnam");
    expect(regionOf("DE", "FRA")).toBe("weur");
    expect(regionOf("PL", "WAW")).toBe("eeur");
    expect(regionOf("AU", "SYD")).toBe("oc");
    expect(regionOf("BR", "GRU")).toBe("sam");
    expect(regionOf("ZA", "JNB")).toBe("afr");
    expect(regionOf("AE", "DXB")).toBe("me");
    expect(regionOf("jp", null)).toBe("apac");
  });

  it("分からない場所ではヒントを付けない", () => {
    expect(regionOf(null, "NRT")).toBeUndefined();
    expect(regionOf("XX", "NRT")).toBeUndefined();
  });

  it("変数のヒントは知っている地域の名前だけを受ける", () => {
    expect(hint("apac")).toBe("apac");
    expect(hint("")).toBeUndefined();
    expect(() => hint("tokyo")).toThrow("unknown location hint");
  });
});
