// Local persistence check. Use the real planner and SQLite but intercept the
// handoff to the engine so a retry cannot mutate any Iceberg table.
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { expect, it } from "vitest";
import type { SessionInfo } from "../src/core/types";
import { CoreWasm, uuid7 } from "../src/core/wasm";
import { transactions } from "../src/node/transactions";
import { coreModule } from "./harness";

it.runIf(process.env.SHIROKUMA_RECEIPT_SCALE === "1")(
  "reopens 20k persisted DML receipts and routes each retry to its exact statement and ID",
  { timeout: 180_000 },
  async () => {
    const dir = mkdtempSync(join(tmpdir(), "lh-receipts-"));
    const file = join(dir, "edge.db");
    let db = new DatabaseSync(file);
    try {
      const session = { database: "D", schema: "S" } as SessionInfo;
      const core = new CoreWasm(coreModule);
      let dispatch = transactions(db);
      const history: { key: string; id: string; sql: string }[] = [];
      const ok = async () => new Response();
      db.exec("BEGIN");
      for (let i = 1; i <= 20_000; i++) {
        const key = "session-" + (i % 100);
        const id = uuid7();
        const sql = `UPDATE t SET v=v+1 WHERE id=${i}`;
        await dispatch(core, key, "BEGIN", session, undefined, ok);
        await dispatch(core, key, sql, session, undefined, ok);
        await dispatch(core, key, "COMMIT", session, id, ok);
        history.push({ key, id, sql });
      }
      db.exec("COMMIT");
      db.close();
      db = new DatabaseSync(file);
      dispatch = transactions(db);
      const count = () => db.prepare("SELECT COUNT(*) AS n FROM point_receipts").get()?.n;
      expect(count()).toBe(history.length);
      for (const { key, id, sql } of history.reverse()) {
        let calls = 0;
        await dispatch(core, key, "COMMIT", session, id.toUpperCase(), async (text, op) => {
          if (text !== sql || op !== id.toLowerCase()) throw new Error("retry mismatch " + id);
          calls++;
          return new Response();
        });
        if (calls !== 1) throw new Error("retry count " + calls);
      }
      expect(count()).toBe(history.length);
      expect(db.prepare("SELECT COUNT(*) AS n FROM point_batches").get()?.n).toBe(0);
    } finally {
      db.close();
      rmSync(dir, { recursive: true, force: true });
    }
  },
);
