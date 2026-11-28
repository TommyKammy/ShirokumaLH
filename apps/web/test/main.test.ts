import { expect, it } from "vitest";
import { APP_NAME } from "../src/main";

it("アプリ名", () => {
  expect(APP_NAME).toBe("ShirokumaLH");
});
