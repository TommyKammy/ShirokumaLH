import { migrateCheckpointSchema } from "./checkpoint";
import { PAT_SCHEMA_SQL } from "./pat-store";

// 1A-09 までは authz_log のみ。既存の行は書き換えず、最後に対応スキーマ版を記録する。
// 両ターゲットで初期化の各文を再実行できるようにする。PAT の管理表は既存の台帳を変えずに追加する。
// チェックポイント表は ACCOUNT_CHECKPOINT_ENABLED=1 の検証用 opt-in のときだけ作成する（既定は正本のみ）。
export function migrateAccount(
  sql: (statement: string) => Record<string, unknown>[],
  options: { checkpoints?: boolean } = {},
): void {
  const tables = sql(
    "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('authz_log','account_schema')",
  ).map((row) => row.name);
  if (tables.includes("account_schema")) {
    const versions = sql("SELECT version FROM account_schema");
    if (!tables.includes("authz_log") || versions.length > 1 || (versions.length && versions[0]!.version !== 1)) {
      throw Error("incompatible account storage");
    }
    sql(PAT_SCHEMA_SQL);
    if (versions.length) {
      if (options.checkpoints === true) migrateCheckpointSchema(sql);
      return;
    }
  }
  sql("CREATE TABLE IF NOT EXISTS authz_log (version INTEGER PRIMARY KEY, entry TEXT NOT NULL)");
  sql(
    "CREATE TABLE IF NOT EXISTS account_schema (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL)",
  );
  sql("INSERT INTO account_schema (id, version) VALUES (1, 1)");
  sql(PAT_SCHEMA_SQL);
  if (options.checkpoints === true) migrateCheckpointSchema(sql);
}

// 復元専用の設定。起動ごとに利用者を切断しないよう、失効記録と復元IDは同じトランザクションに置く。
export function invalidateAfterRestore(
  sql: (statement: string, ...values: string[]) => Record<string, unknown>[],
  restoreId: string,
): void {
  if (!/^[a-f0-9]{32}$/.test(restoreId)) throw Error("invalid restore ID");
  sql("CREATE TABLE IF NOT EXISTS account_restores (id TEXT PRIMARY KEY)");
  if (sql("SELECT id FROM account_restores WHERE id=?", restoreId).length) return;
  const state = sql("SELECT COUNT(*) n, MIN(version) first, MAX(version) last FROM authz_log")[0]!;
  if (!state.n || state.first !== 1 || state.n !== state.last) throw Error("incomplete account log");
  sql(PAT_SCHEMA_SQL);
  sql("DELETE FROM account_pats");
  sql(
    "INSERT INTO authz_log(version,entry) SELECT MAX(version)+1, ? FROM authz_log",
    JSON.stringify({ type: "invalidate_sessions" }),
  );
  sql("INSERT INTO account_restores(id) VALUES(?)", restoreId);
}
