import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import type { DatabaseSync } from "node:sqlite";
import type { DeviceDB } from "../auth/device";

// 0001 を適用済みのネイティブ環境にも D1 と同じ追加分を適用する。
export function deviceDB(db: DatabaseSync, migrationPath: string): DeviceDB {
  db.exec(readFileSync(join(dirname(migrationPath), "0002_cli_device.sql"), "utf8"));
  return async (sql, ...args) => db.prepare(sql).get(...args) ?? null;
}
