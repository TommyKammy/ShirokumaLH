// Native single-Edge subset. The durable Task owns execution and retries;
// no session token or SQL supplied by a caller is saved by the scheduler.
import { tableFromIPC } from "apache-arrow";
import { edgeError } from "../core/wasm";

const id = "[A-Z_][A-Z0-9_]{0,62}";
const table = `${id}\\.${id}\\.${id}`;
const create = new RegExp(`^CREATE DYNAMIC TABLE (${table}) TARGET_LAG *= *'([1-9][0-9]{0,3}) (MINUTES?|SECONDS?)' WAREHOUSE *= *(${id}) AS SELECT (${id}) *, *COUNT\\(\\*\\) AS LINES *, *(SUM|MIN|MAX)\\((${id})\\) AS NET FROM (${table}) GROUP BY \\5$`);
const refresh = new RegExp(`^ALTER DYNAMIC TABLE (${table}) REFRESH$`);
function task(target: string) {
  const [db, schema, name] = target.split(".");
  return `${db}.${schema}.LH_DT_${name}`;
}

// Two independently scheduled parents. Each child owns a cursor per parent;
// consuming both in one MERGE also covers a deletion on either side.
const joined = new RegExp(String.raw`^CREATE DYNAMIC TABLE (${table}) TARGET_LAG *= *'([1-9][0-9]{0,3}) (MINUTES?|SECONDS?)' WAREHOUSE *= *(${id}) AS SELECT A\.(${id}) *, *COUNT\(\*\) AS LINES *, *SUM\(A\.(${id}) *([+-]) *B\.(${id})\) AS NET FROM (${table}) A (?:INNER )?JOIN (${table}) B ON A\.\5 *= *B\.\5 GROUP BY A\.\5$`);
function joinPlan(m: RegExpExecArray) {
  const [,target,lag,unit,warehouse,key,x,op,y,left,right] = m;
  const minutes = Number(lag)/(unit!.startsWith("SECOND") ? 60 : 1);
  const l = target+"_LH_LEFT", r = target+"_LH_RIGHT";
  if (!Number.isInteger(minutes) || minutes > 1440 || ["LINES","NET"].includes(key!) ||
      new Set([target,left,right,l,r]).size !== 5)
    throw edgeError("INVALID_PARAMETER_VALUE","Expected two distinct sources and a separate target.");
  const aggregate = `SELECT A.${key} AS ${key}, COUNT(*) AS lines, SUM(A.${x}${op}B.${y}) AS net FROM ${left} A JOIN ${right} B ON A.${key}=B.${key} GROUP BY A.${key}`;
  const name = task(target!);
  return [
    `CREATE STREAM ${l} ON TABLE ${left}`,
    `CREATE STREAM ${r} ON TABLE ${right}`,
    `CREATE TABLE ${target} AS ${aggregate}`,
    `CREATE TASK ${name} WAREHOUSE = ${warehouse} SCHEDULE = '${minutes} MINUTES' AS MERGE INTO ${target} t USING (SELECT k.${key},o.lines,o.net FROM (SELECT ${key} FROM ${l} UNION SELECT ${key} FROM ${r}) k LEFT JOIN (${aggregate}) o ON k.${key}=o.${key}) s ON t.${key}=s.${key}
     WHEN MATCHED AND s.lines IS NULL THEN DELETE
     WHEN MATCHED THEN UPDATE SET lines=s.lines,net=s.net
     WHEN NOT MATCHED AND s.lines IS NOT NULL THEN INSERT (${key},lines,net) VALUES (s.${key},s.lines,s.net)`,
    `ALTER TASK ${name} RESUME`,
  ];
}

export function dynamicPlan(sql: string): string[] | undefined {
  if (!/^\s*(?:CREATE|ALTER|SHOW)\s+DYNAMIC\s+TABLES?\b/i.test(sql)) return;
  const cmd = sql.trim().replace(/;$/, "").trim().replace(/\s+/g, " ").toUpperCase();
  if (cmd === "SHOW DYNAMIC TABLES") return ["SHOW TASKS IN ACCOUNT STARTS WITH 'LH_DT_'"];
  const manual = refresh.exec(cmd);
  if (manual) return [`EXECUTE TASK ${task(manual[1]!)}`];
  const pair = joined.exec(cmd);
  if (pair) return joinPlan(pair);
  const parts = create.exec(cmd);
  if (!parts) throw edgeError("FEATURE_NOT_SUPPORTED", "Expected a single grouped COUNT and SUM, MIN or MAX with fully qualified names.");
  const [,target,lag,unit,warehouse,key,fn,amount,source] = parts;
  const minutes = Number(lag) / (unit!.startsWith("SECOND") ? 60 : 1);
  if (!Number.isInteger(minutes) || minutes > 1440 || target === source || key === "LINES" || key === "NET")
    throw edgeError("INVALID_PARAMETER_VALUE", "Expected a distinct source and target, a valid key and 1-1440 whole minutes.");
  const stream = target + "_LH_CHANGES";
  if (source === stream) throw edgeError("INVALID_PARAMETER_VALUE", "Reserved stream name.");
  const name = task(target!);
  const aggregate = `SELECT ${key}, COUNT(*) AS lines, ${fn}(${amount}) AS net FROM ${source} GROUP BY ${key}`;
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
  const sources = plan.slice(0,-3).map(sql => sql.split(" ").at(-1)!);
  const source = sources[0]!;
  const target = plan.at(-1)!.split(" ")[2]!;
  const minutes = Number(/SCHEDULE = '(\d+) MINUTES'/.exec(plan.at(-2)!)![1]);
  const seen = new Set<string>();
  const cursors = new Set<string>();
  const active = new Set([target]);
  function visit(tableName:string) {
    const parent = task(tableName);
    if (active.has(parent)) throw edgeError("INVALID_PARAMETER_VALUE","Dynamic dependency cycle.");
    if (seen.has(parent)) return;
    const parentId = lookup.get(parent)?.task_id;
    if (!parentId) return;
    active.add(parent);
    const input = inputs.get(parentId);
    if (input?.minutes !== minutes || typeof input.source !== "string")
      throw edgeError("FEATURE_NOT_SUPPORTED","Chained models must use the same TARGET_LAG.");
    const ancestors = input.source.split(",");
    for (const suffix of ancestors.length === 1 ? ["_LH_CHANGES"] : ["_LH_LEFT","_LH_RIGHT"])
      cursors.add(tableName + suffix);
    for (const next of ancestors) visit(next);
    active.delete(parent);
    seen.add(parent);
  }
  sources.forEach(visit);
  if (seen.size) {
    const rows = (await tasks()).rows;
    for (const parent of seen) {
      if (!rows.some(r => name(r)===parent && registered(r)))
        throw edgeError("OBJECT_NOT_FOUND","Dynamic source task was removed or replaced.");
    }
    if (sources.length === 2) {
      const guard = [...cursors].map(s => `SYSTEM$STREAM_HAS_DATA('${s}')`).join(" OR ");
      // Do not materialize an already stale pair, even on the first CTAS.
      const response = await child(`SELECT (${guard}) AS LH_PARENT_PENDING`);
      if (!response.ok) return response;
      const state = tableFromIPC(new Uint8Array(await response.arrayBuffer()));
      if (state.numRows !== 1 || state.getChildAt(0)?.get(0) !== false)
        throw edgeError("COMMIT_CONFLICT", "Refresh the dynamic parents before creating this join.");
      plan = [...plan];
      plan[3] = plan[3]!.replace("o.net FROM", `o.net, (${guard}) AS LH_PARENT_PENDING FROM`);
    }
    if (sources.length === 1) {
      plan = [...plan];
      plan[2] = plan[2]!.replace(/SCHEDULE = '[^']+'/, "AFTER "+task(source));
    }
  }
  const [,key,amount,rightAmount] = /SELECT (?:A\.)?(\w+)(?: AS \w+)?, COUNT\(\*\) AS lines, (?:SUM|MIN|MAX)\((?:A\.)?(\w+)(?:[+-]B\.(\w+))?\)/.exec(plan.at(-3)!)!;
  const keys = sources.map(s=>s+"."+key);
  const lineage = JSON.stringify({
    [key!]: keys,
    LINES: [...sources.map(s=>s+".*"),...keys],
    NET: [...new Set([source+"."+amount,...(rightAmount?[sources[1]+"."+rightAmount]:[]),...keys])],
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
    const row = (await tasks()).rows.find(r => name(r) === target);
    if (typeof row?.[12] !== "string") throw edgeError("OBJECT_NOT_FOUND","Missing refresh task.");
    db.prepare("INSERT OR REPLACE INTO dynamic_inputs VALUES(?,?,?,?)").run(row[12],sources.join(","),lineage,minutes);
    db.prepare("INSERT OR REPLACE INTO dynamic_tasks VALUES(?,?)").run(target,row[12]);
    const result = await run(plan.at(-1)!);
    if (!result.ok) await rollback();
    return result;
  } catch (error) {
    await rollback();
    throw error;
  }
}
