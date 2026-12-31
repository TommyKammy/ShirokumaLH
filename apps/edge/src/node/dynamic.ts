// Native single-Edge subset. The durable Task owns execution and retries;
// no session token or SQL supplied by a caller is saved by the scheduler.
import { tableFromIPC } from "apache-arrow";
import { edgeError } from "../core/wasm";

const id = /^[A-Z_][A-Z0-9_]{0,62}$/;
function task(target: string) {
  const [db, schema, name] = target.split(".");
  return `${db}.${schema}.LH_DT_${name}`;
}

type Model = {
  sources: string[];
  lineage: string;
  minutes: number;
  statement: (guard?: string) => string;
};
type Plan = string[] & { model?: Model };
const columnName = (s: string) =>
  s.startsWith('"') ? s.slice(1, -1).replaceAll('""', '"') : s;
function unsupported(): never {
  throw edgeError(
    "FEATURE_NOT_SUPPORTED",
    "Expected a grouped COUNT(*) and SUM, MIN or MAX with fully qualified tables.",
  );
}

// Keep quoted column names intact. Only recognized tokens enter generated SQL.
export function dynamicPlan(sql: string): Plan | undefined {
  if (!/^\s*(?:CREATE|ALTER|SHOW)\s+DYNAMIC\s+TABLES?\b/i.test(sql)) return;
  const tokens =
    sql
      .trim()
      .replace(/;$/, "")
      .match(/"(?:[^"\r\n]|"")*"|'[^']*'|[a-zA-Z0-9_]+|\S/g)
      ?.map((t) => (t.startsWith('"') ? t : t.toUpperCase())) ?? [];
  let i = 0;
  const take = () => tokens[i++] ?? unsupported();
  const eat = (s: string) => {
    if (tokens[i] !== s) return false;
    i++;
    return true;
  };
  const need = (s: string) => {
    if (!eat(s)) unsupported();
  };
  const end = () => {
    if (i !== tokens.length) unsupported();
  };
  function identifier(column = false) {
    const t = take();
    if (id.test(t)) return t;
    if (t.startsWith('"') && t.length > 2 && t.endsWith('"')) {
      const name = columnName(t);
      if (column && name.length <= 63 && !/[\x00-\x1f]/.test(name)) return t;
      if (id.test(name)) return name;
    }
    return unsupported();
  }
  const col = () => identifier(true);
  function table() {
    const db = identifier();
    need(".");
    const schema = identifier();
    need(".");
    return [db, schema, identifier()].join(".");
  }
  if (eat("SHOW")) {
    need("DYNAMIC");
    need("TABLES");
    end();
    return [listing];
  }
  const manual = eat("ALTER");
  if (!manual) need("CREATE");
  need("DYNAMIC");
  need("TABLE");
  const target = table(),
    name = task(target);
  if (manual) {
    need("REFRESH");
    end();
    return [`EXECUTE TASK ${name}`];
  }
  need("TARGET_LAG");
  need("=");
  const lag =
    /^'([1-9][0-9]{0,4})\s+(MINUTES?|SECONDS?)'$/.exec(take()) ?? unsupported();
  const minutes = Number(lag[1]) / (lag[2]!.startsWith("SECOND") ? 60 : 1);
  if (!Number.isInteger(minutes) || minutes > 1440)
    throw edgeError(
      "INVALID_PARAMETER_VALUE",
      "Expected 1-1440 whole minutes.",
    );
  need("WAREHOUSE");
  need("=");
  const warehouse = identifier();
  need("AS");
  need("SELECT");
  const pair = tokens[i] === "A" && tokens[i + 1] === ".";
  function keyRef() {
    if (pair) {
      need("A");
      need(".");
    }
    return col();
  }
  const key = keyRef();
  need(",");
  need("COUNT");
  need("(");
  need("*");
  need(")");
  need("AS");
  const count = col();
  const metrics: {
    fn: string;
    alias: string;
    x: string;
    op: string;
    y: string;
  }[] = [];
  while (eat(",")) {
    const fn = take();
    if (!["SUM", "MIN", "MAX"].includes(fn)) unsupported();
    need("(");
    const x = keyRef();
    let op = "",
      y = "";
    if (pair) {
      op = take();
      if (op !== "+" && op !== "-") unsupported();
      need("B");
      need(".");
      y = col();
    }
    need(")");
    need("AS");
    metrics.push({ fn, alias: col(), x, op, y });
  }
  if (!metrics.length) unsupported();
  const columns = [count, ...metrics.map((m) => m.alias)];
  const names = [key, ...columns].map(columnName);
  if (
    new Set(names).size !== names.length ||
    names.some((n) => n.toUpperCase() === "LH_PARENT_PENDING")
  )
    throw edgeError(
      "INVALID_PARAMETER_VALUE",
      "Duplicate or reserved output column.",
    );
  need("FROM");
  const source = table(),
    sources = [source];
  if (pair) {
    need("A");
    eat("INNER");
    need("JOIN");
    sources.push(table());
    need("B");
    need("ON");
    need("A");
    need(".");
    if (columnName(col()) !== columnName(key)) unsupported();
    need("=");
    need("B");
    need(".");
    if (columnName(col()) !== columnName(key)) unsupported();
  }
  need("GROUP");
  need("BY");
  if (columnName(keyRef()) !== columnName(key)) unsupported();
  end();
  const streams = (pair ? ["_LH_LEFT", "_LH_RIGHT"] : ["_LH_CHANGES"]).map(
    (s) => target + s,
  );
  if (
    new Set([target, ...sources, ...streams]).size !==
    1 + sources.length + streams.length
  )
    throw edgeError(
      "INVALID_PARAMETER_VALUE",
      "Expected distinct sources, streams and target.",
    );
  const ref = (t: string, c: string) =>
    t + "." + (id.test(columnName(c)) ? columnName(c) : c);
  const keys = sources.map((s) => ref(s, key));
  const edges: Record<string, string[]> = Object.create(null);
  edges[columnName(key)] = keys;
  edges[columnName(count)] = [...sources.map((s) => s + ".*"), ...keys];
  const fields = metrics.map(({ fn, alias, x, op, y }) => {
    edges[columnName(alias)] = [
      ...new Set([
        ref(source, x),
        ...(pair ? [ref(sources[1]!, y)] : []),
        ...keys,
      ]),
    ];
    const argument = pair ? `A.${x}${op}B.${y}` : x;
    return `${fn}(${argument}) AS ${alias}`;
  });
  const from = pair
    ? `${source} A JOIN ${sources[1]} B ON A.${key}=B.${key}`
    : source;
  const group = pair ? "A." + key : key;
  const aggregate = `SELECT ${group} AS ${key}, COUNT(*) AS ${count}, ${fields.join(", ")} FROM ${from} GROUP BY ${group}`;
  const changed = pair
    ? `SELECT ${key} FROM ${streams[0]} UNION SELECT ${key} FROM ${streams[1]}`
    : `SELECT DISTINCT ${key} FROM ${streams[0]}`;
  const same = (l: string, r: string) =>
    `(${l}.${key}=${r}.${key} OR (${l}.${key} IS NULL AND ${r}.${key} IS NULL))`;
  const when = pair ? "" : ` WHEN SYSTEM$STREAM_HAS_DATA('${streams[0]}')`;
  const statement = (
    guard?: string,
  ) => `CREATE TASK ${name} WAREHOUSE = ${warehouse} SCHEDULE = '${minutes} MINUTES'${when} AS MERGE INTO ${target} t USING (SELECT k.${key},${columns.map((c) => "o." + c).join(",")}${guard ? ", (" + guard + ") AS LH_PARENT_PENDING" : ""} FROM (${changed}) k LEFT JOIN (${aggregate}) o ON ${same("k", "o")}) s ON ${same("t", "s")}
     WHEN MATCHED AND s.${count} IS NULL THEN DELETE
     WHEN MATCHED THEN UPDATE SET ${columns.map((c) => c + "=s." + c).join(",")}
     WHEN NOT MATCHED AND s.${count} IS NOT NULL THEN INSERT (${[key, ...columns].join(",")}) VALUES (${[key, ...columns].map((c) => "s." + c).join(",")})`;
  const plan: Plan = [
    ...streams.map((s, j) => `CREATE STREAM ${s} ON TABLE ${sources[j]}`),
    `CREATE TABLE ${target} AS ${aggregate}`,
    statement(),
    `ALTER TASK ${name} RESUME`,
  ];
  plan.model = { sources, lineage: JSON.stringify(edges), minutes, statement };
  return plan;
}

type Execute = (sql: string) => Promise<Response>;
const listing = "SHOW TASKS IN ACCOUNT STARTS WITH 'LH_DT_'";

// A prefix is only a search hint. Bind manual refresh and discovery to the
// original task ID, including after a task is dropped and its name reused.
export async function executeDynamic(
  db: import("node:sqlite").DatabaseSync,
  plan: Plan,
  run: Execute,
  child: Execute,
) {
  db.exec(
    "CREATE TABLE IF NOT EXISTS dynamic_tasks(name TEXT PRIMARY KEY, task_id TEXT NOT NULL)",
  );
  db.exec(
    "CREATE TABLE IF NOT EXISTS dynamic_inputs(task_id TEXT PRIMARY KEY, source TEXT NOT NULL, lineage TEXT NOT NULL, minutes INTEGER NOT NULL)",
  );
  const inputs = db.prepare(
    "SELECT source,lineage,minutes FROM dynamic_inputs WHERE task_id=?",
  );
  const lookup = db.prepare("SELECT task_id FROM dynamic_tasks WHERE name=?");
  const name = (row: unknown[]) => [row[1], row[2], row[0]].join(".");
  const registered = (row: unknown[]) =>
    typeof row[12] === "string" && lookup.get(name(row))?.task_id === row[12];
  async function tasks() {
    const response = await child(listing);
    if (!response.ok)
      throw edgeError("FEATURE_NOT_SUPPORTED", "Cannot inspect tasks.");
    return (await response.json()) as { rows: unknown[][] };
  }
  if (plan[0] === listing) {
    const response = await run(listing);
    if (!response.ok) return response;
    const body = (await response.json()) as {
      rows: unknown[][];
      columns?: { name: string; type: string }[];
    };
    body.rows = body.rows.filter(registered);
    if (body.columns?.length) {
      for (const column of [
        "INITIAL_MODE",
        "REFRESH_POLICY",
        "POLICY_REASON",
        "SOURCE_TABLE",
        "COLUMN_LINEAGE",
      ])
        body.columns.push({ ...body.columns[0]!, name: column });
      for (const row of body.rows) {
        const input = inputs.get(String(row[12]));
        // Policy, not an assertion that the latest scheduled attempt succeeded.
        row.push(
          "FULL",
          "INCREMENTAL",
          String(input?.source).includes(",")
            ? "UNION_OF_PARENT_STREAM_KEYS"
            : "DISTINCT_STREAM_KEYS",
          input?.source ?? null,
          input?.lineage ?? null,
        );
      }
    }
    return Response.json(body);
  }
  if (plan.length === 1) {
    const target = plan[0]!.slice("EXECUTE TASK ".length);
    if (
      !(await tasks()).rows.some(
        (row) => name(row) === target && registered(row),
      )
    )
      throw edgeError("OBJECT_NOT_FOUND", "Dynamic table not found.");
    return run(plan[0]!);
  }
  const { sources, lineage, minutes, statement } = plan.model ?? unsupported();
  const source = sources[0]!;
  const target = plan.at(-1)!.split(" ")[2]!;
  const seen = new Set<string>();
  const cursors = new Set<string>();
  const active = new Set([target]);
  function visit(tableName: string) {
    const parent = task(tableName);
    if (active.has(parent))
      throw edgeError("INVALID_PARAMETER_VALUE", "Dynamic dependency cycle.");
    if (seen.has(parent)) return;
    const parentId = lookup.get(parent)?.task_id;
    if (!parentId) return;
    active.add(parent);
    const input = inputs.get(parentId);
    if (input?.minutes !== minutes || typeof input.source !== "string")
      throw edgeError(
        "FEATURE_NOT_SUPPORTED",
        "Chained models must use the same TARGET_LAG.",
      );
    const ancestors = input.source.split(",");
    for (const suffix of ancestors.length === 1
      ? ["_LH_CHANGES"]
      : ["_LH_LEFT", "_LH_RIGHT"])
      cursors.add(tableName + suffix);
    for (const next of ancestors) visit(next);
    active.delete(parent);
    seen.add(parent);
  }
  sources.forEach(visit);
  if (seen.size) {
    const rows = (await tasks()).rows;
    for (const parent of seen) {
      if (!rows.some((r) => name(r) === parent && registered(r)))
        throw edgeError(
          "OBJECT_NOT_FOUND",
          "Dynamic source task was removed or replaced.",
        );
    }
    if (sources.length === 2) {
      const guard = [...cursors]
        .map((s) => `SYSTEM$STREAM_HAS_DATA('${s}')`)
        .join(" OR ");
      // Do not materialize an already stale pair, even on the first CTAS.
      const response = await child(`SELECT (${guard}) AS LH_PARENT_PENDING`);
      if (!response.ok) return response;
      const state = tableFromIPC(new Uint8Array(await response.arrayBuffer()));
      if (state.numRows !== 1 || state.getChildAt(0)?.get(0) !== false)
        throw edgeError(
          "COMMIT_CONFLICT",
          "Refresh the dynamic parents before creating this join.",
        );
      plan = [...plan];
      plan[3] = statement(guard);
    }
    if (sources.length === 1) {
      plan = [...plan];
      plan[2] = plan[2]!.replace(/SCHEDULE = '[^']+'/, "AFTER " + task(source));
    }
  }
  const created: string[] = [];
  let registeredId: string | undefined;
  const rollback = async () => {
    if (registeredId) {
      db.prepare("DELETE FROM dynamic_tasks WHERE name=? AND task_id=?").run(
        target,
        registeredId,
      );
      db.prepare("DELETE FROM dynamic_inputs WHERE task_id=?").run(
        registeredId,
      );
    }
    for (const sql of created.reverse()) {
      try {
        await child(sql);
      } catch {
        /* Preserve the original DDL failure. */
      }
    }
  };
  try {
    for (const sql of plan.slice(0, -1)) {
      const reply = await child(sql);
      if (!reply.ok) {
        await rollback();
        return reply;
      }
      const [, kind, object] = sql.split(" ");
      created.push(`DROP ${kind} IF EXISTS ${object}`);
      await reply.body?.cancel();
    }
    const row = (await tasks()).rows.find((r) => name(r) === target);
    if (typeof row?.[12] !== "string")
      throw edgeError("OBJECT_NOT_FOUND", "Missing refresh task.");
    registeredId = row[12];
    db.prepare(
      "INSERT OR REPLACE INTO dynamic_inputs(task_id,source,lineage,minutes) VALUES(?,?,?,?)",
    ).run(row[12], sources.join(","), lineage, minutes);
    db.prepare("INSERT OR REPLACE INTO dynamic_tasks VALUES(?,?)").run(
      target,
      row[12],
    );
    const result = await run(plan.at(-1)!);
    if (!result.ok) await rollback();
    return result;
  } catch (error) {
    await rollback();
    throw error;
  }
}
