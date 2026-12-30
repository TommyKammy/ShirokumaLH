// Native single-Edge subset. The durable Task owns execution and retries;
// no session token or SQL supplied by a caller is saved by the scheduler.
import { edgeError } from "../core/wasm";

const id = "[A-Z_][A-Z0-9_]{0,62}";
const table = `${id}\\.${id}\\.${id}`;
const create = new RegExp(`^CREATE DYNAMIC TABLE (${table}) TARGET_LAG *= *'([1-9][0-9]{0,3}) (MINUTES?|SECONDS?)' WAREHOUSE *= *(${id}) AS SELECT (${id}) *, *COUNT\\(\\*\\) AS LINES *, *SUM\\((${id})\\) AS NET FROM (${table}) GROUP BY \\5$`);
const refresh = new RegExp(`^ALTER DYNAMIC TABLE (${table}) REFRESH$`);
function task(target: string) {
  const [db, schema, name] = target.split(".");
  return `${db}.${schema}.LH_DT_${name}`;
}

export function dynamicPlan(sql: string): string[] | undefined {
  if (!/^\s*(?:CREATE|ALTER|SHOW)\s+DYNAMIC\s+TABLES?\b/i.test(sql)) return;
  const cmd = sql.trim().replace(/;$/, "").trim().replace(/\s+/g, " ").toUpperCase();
  if (cmd === "SHOW DYNAMIC TABLES") return ["SHOW TASKS IN ACCOUNT STARTS WITH 'LH_DT_'"];
  const manual = refresh.exec(cmd);
  if (manual) return [`EXECUTE TASK ${task(manual[1]!)}`];
  const parts = create.exec(cmd);
  if (!parts) throw edgeError("FEATURE_NOT_SUPPORTED", "Expected a single grouped COUNT and SUM with fully qualified names.");
  const [,target,lag,unit,warehouse,key,amount,source] = parts;
  const minutes = Number(lag) / (unit!.startsWith("SECOND") ? 60 : 1);
  if (!Number.isInteger(minutes) || minutes > 1440 || target === source || key === "LINES" || key === "NET")
    throw edgeError("INVALID_PARAMETER_VALUE", "Expected a distinct source and target, a valid key and 1-1440 whole minutes.");
  const stream = target + "_LH_CHANGES";
  if (source === stream) throw edgeError("INVALID_PARAMETER_VALUE", "Reserved stream name.");
  const name = task(target!);
  const aggregate = `SELECT ${key}, COUNT(*) AS lines, SUM(${amount}) AS net FROM ${source} GROUP BY ${key}`;
  const same = (l: string,r: string) => `(${l}.${key}=${r}.${key} OR (${l}.${key} IS NULL AND ${r}.${key} IS NULL))`;
  return [
    `CREATE STREAM ${stream} ON TABLE ${source}`,
    `CREATE TABLE ${target} AS ${aggregate}`,
    `CREATE TASK ${name} WAREHOUSE = ${warehouse} SCHEDULE = '${minutes} MINUTES' WHEN SYSTEM$STREAM_HAS_DATA('${stream}') AS MERGE INTO ${target} t USING (SELECT k.${key},o.lines,o.net FROM (SELECT DISTINCT ${key} FROM ${stream}) k LEFT JOIN (${aggregate}) o ON ${same("k","o")}) s ON ${same("t","s")}
     WHEN MATCHED AND s.lines IS NULL THEN DELETE
     WHEN MATCHED THEN UPDATE SET lines=s.lines,net=s.net
     WHEN NOT MATCHED AND s.lines IS NOT NULL THEN INSERT (${key},lines,net) VALUES (s.${key},s.lines,s.net)`,
    `ALTER TASK ${name} RESUME`,
  ];
}

type Execute = (sql: string) => Promise<Response>;
const listing = "SHOW TASKS IN ACCOUNT STARTS WITH 'LH_DT_'";

// A prefix is only a search hint. Bind manual refresh and discovery to the
// original task ID, including after a task is dropped and its name reused.
export async function executeDynamic(db: import("node:sqlite").DatabaseSync, plan: string[], run: Execute, child: Execute) {
  db.exec("CREATE TABLE IF NOT EXISTS dynamic_tasks(name TEXT PRIMARY KEY, task_id TEXT NOT NULL)");
  db.exec("CREATE TABLE IF NOT EXISTS dynamic_inputs(task_id TEXT PRIMARY KEY, source TEXT NOT NULL, lineage TEXT NOT NULL, minutes INTEGER NOT NULL)");
  const inputs = db.prepare("SELECT source,lineage,minutes FROM dynamic_inputs WHERE task_id=?");
  const lookup = db.prepare("SELECT task_id FROM dynamic_tasks WHERE name=?");
  const name = (row: unknown[]) => [row[1],row[2],row[0]].join(".");
  const registered = (row: unknown[]) => typeof row[12] === "string" && lookup.get(name(row))?.task_id === row[12];
  async function tasks() {
    const response = await child(listing);
    if (!response.ok) throw edgeError("FEATURE_NOT_SUPPORTED", "Cannot inspect tasks.");
    return await response.json() as {rows: unknown[][]};
  }
  if (plan[0] === listing) {
    const response = await run(listing);
    if (!response.ok) return response;
    const body = await response.json() as {rows: unknown[][];columns?: {name:string;type:string}[]};
    body.rows = body.rows.filter(registered);
    if (body.columns?.length) {
      for (const column of ["SOURCE_TABLE","COLUMN_LINEAGE"])
        body.columns.push({...body.columns[0]!,name:column});
      for (const row of body.rows) {
        const input = inputs.get(String(row[12]));
        row.push(input?.source ?? null,input?.lineage ?? null);
      }
    }
    return Response.json(body);
  }
  if (plan.length === 1) {
    const target = plan[0]!.slice("EXECUTE TASK ".length);
    if (!(await tasks()).rows.some(row => name(row) === target && registered(row)))
      throw edgeError("OBJECT_NOT_FOUND", "Dynamic table not found.");
    return run(plan[0]!);
  }
  // Only the canonical grouped plan is accepted. Record direct edges, so
  // traversal needs no information about ancestors the caller cannot see.
  const source = plan[0]!.split(" ").at(-1)!;
  const parent = task(source);
  const parentId = lookup.get(parent)?.task_id;
  const minutes = Number(/SCHEDULE = '(\d+) MINUTES'/.exec(plan[2]!)![1]);
  if (parentId) {
    if (inputs.get(parentId)?.minutes !== minutes)
      throw edgeError("FEATURE_NOT_SUPPORTED","Chained models must use the same TARGET_LAG.");
    if (!(await tasks()).rows.some(r => name(r)===parent && registered(r)))
      throw edgeError("OBJECT_NOT_FOUND","Dynamic source task was removed or replaced.");
    plan = [...plan];
    plan[2] = plan[2]!.replace(/SCHEDULE = '[^']+'/, "AFTER "+parent);
  }
  const [,key,amount] = /SELECT (\w+), COUNT\(\*\) AS lines, SUM\((\w+)\)/.exec(plan[1]!)!;
  const lineage = JSON.stringify({
    [key!]: [source+"."+key],
    LINES: [source+".*",source+"."+key],
    NET: [...new Set([source+"."+amount,source+"."+key])],
  });
  const created: string[] = [];
  const rollback = async () => {
    for (const sql of created.reverse()) {
      try { await child(sql); } catch { /* Preserve the original DDL failure. */ }
    }
  };
  try {
    for (const sql of plan.slice(0,-1)) {
      const reply = await child(sql);
      if (!reply.ok) { await rollback(); return reply; }
      const [,kind,object] = sql.split(" ");
      created.push(`DROP ${kind} IF EXISTS ${object}`);
      await reply.body?.cancel();
    }
    const target = plan[3]!.split(" ")[2]!;
    const row = (await tasks()).rows.find(r => name(r) === target);
    if (typeof row?.[12] !== "string") throw edgeError("OBJECT_NOT_FOUND","Missing refresh task.");
    db.prepare("INSERT OR REPLACE INTO dynamic_inputs VALUES(?,?,?,?)").run(row[12],source,lineage,minutes);
    db.prepare("INSERT OR REPLACE INTO dynamic_tasks VALUES(?,?)").run(target,row[12]);
    const result = await run(plan[3]!);
    if (!result.ok) await rollback();
    return result;
  } catch (error) {
    await rollback();
    throw error;
  }
}
