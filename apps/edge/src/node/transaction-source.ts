// Materialize only a small, losslessly representable relation. The source is
// read by the normal authorized session, including its own earlier writes.
// Persist ordinary SQL so retry never needs to query a changed source.
import { DataType, tableFromIPC } from "apache-arrow";
import { CoreFailure, edgeError, type CoreWasm } from "../core/wasm";

const unsupported = (reason: string) => edgeError("FEATURE_NOT_SUPPORTED", reason);
const name = "[A-Z_][A-Z0-9_]*";
const cols = `${name}(?: *, *${name})*`;
const append = new RegExp(`^INSERT INTO (${name}) *(?:[(] *(${cols}) *[)])? *SELECT (${cols}) FROM (${name})$`);
const matched = new RegExp(`^MERGE INTO (${name}) (?:AS )?(${name}) USING (${name}) (?:AS )?(${name}) ON (${name})[.]ID *= *(${name})[.]ID WHEN MATCHED THEN (DELETE|UPDATE SET (${name}) *= *(${name})[.](${name}))$`);

async function read(run: (sql: string) => Promise<Response>, sql: string) {
  const response = await run(sql);
  if (!response.ok) throw response;
  return tableFromIPC(new Uint8Array(await response.arrayBuffer()));
}

export async function captureSource(core: CoreWasm, prior: Map<string,string[]>,
  target: string, sql: string, run: (sql: string) => Promise<Response>): Promise<string[] | undefined> {
  if (!/^[a-zA-Z0-9_.,()=; \t\r\n]+$/.test(sql)) return;
  const text = sql.trim().replace(/;$/, "").trim().toUpperCase().replace(/\s+/g, " ");
  const ins = append.exec(text), merge = matched.exec(text);
  if (!ins && !merge) return;
  if (merge && (merge[2] === merge[4] || merge[5] !== merge[2] || merge[6] !== merge[4] ||
      (merge[8] && (merge[9] !== merge[4] || merge[8] === "ID")))) return;
  if (target !== (ins ?? merge)![1]) throw unsupported("Ambiguous target.");
  const source = ins ? ins[4]! : merge![3]!;
  const fields = ins ? ins[3]!.split(/ *, */) : merge![10] ? ["ID",merge![10]!] : ["ID"];
  if (new Set(fields).size !== fields.length) return;
  const statement = `SELECT ${fields.join(",")} FROM ${source}`;
  const plan = core.call({op:"session_batch", statements:[...(prior.get(source) ?? []),statement]});
  if (!plan.read || plan.table !== source) throw unsupported("Invalid source projection.");
  const projection = await read(run, plan.sql+" LIMIT 0");
  // A write-only destination can still use the original deferred statement.
  const probe = await read(run,`SELECT * FROM ${target} LIMIT 0`).catch(async (err: unknown) => {
    if (err instanceof CoreFailure && err.code === "INSUFFICIENT_PRIVILEGES") return undefined;
    if (err instanceof Response && err.status === 403) {
      const body = await err.clone().json().catch(()=>null) as {error?:{code?:string}} | null;
      if (body?.error?.code === "INSUFFICIENT_PRIVILEGES") return undefined;
    }
    throw err;
  });
  if (!probe) return;
  const schema = probe.schema.fields;
  const names = ins ? ins[2]?.split(/ *, */) ?? schema.map(f=>f.name) :
    merge![8] ? ["ID",merge![8]!] : ["ID"];
  if (names.length !== fields.length || new Set(names).size !== names.length ||
      names.some(n=>!new RegExp(`^${name}$`).test(n))) return;
  for (const [i,n] of names.entries()) {
    const ty = schema.find(f=>f.name===n)?.type;
    const from = projection.schema.fields[i]?.type;
    if (!ty || !from || !DataType.isInt(ty) || !DataType.isInt(from) ||
        !ty.isSigned || !from.isSigned || ty.bitWidth !== from.bitWidth) return;
  }
  const input = await read(run, plan.sql+" LIMIT 65");
  if (input.schema.fields.some((field,i)=>String(field.type)!==String(projection.schema.fields[i]?.type)))
    throw unsupported("Transaction input type changed.");
  if (input.numRows > 64) throw unsupported("Transaction input exceeds 64 rows.");
  const rows: string[][] = [];
  const ids = new Set<string>(), duplicates = new Set<string>();
  for (let i=0; i<input.numRows; i++) {
    const row = fields.map((_,j)=>{
      const value: unknown = input.getChildAt(j)!.get(i);
      if (value === null) return "NULL";
      if (typeof value !== "bigint" && !Number.isSafeInteger(value)) throw unsupported("Inexact transaction input.");
      return String(value);
    });
    if (merge) {
      const id = row[0]!;
      if (id==="NULL") continue;
      if (id.startsWith("-")) throw unsupported("MERGE requires nonnegative IDs.");
      if (ids.has(id)) duplicates.add(id);
      ids.add(id);
    }
    rows.push(row);
  }
  if (!rows.length) return [];
  if (ins) {
    const captured = `INSERT INTO ${target} (${names.join(",")}) `+
      rows.map(r=>"SELECT "+r.join(",")).join(" UNION ALL ")+" /*LH_CAPTURE*/";
    if (captured.length>2048) throw unsupported("Captured transaction exceeds 2048 characters.");
    return [captured];
  }
  if (duplicates.size) {
    const lookup = `SELECT ID FROM ${target} WHERE ID IN (${[...duplicates].join(",")})`;
    const check = core.call({op:"session_batch", statements:[...(prior.get(target) ?? []),lookup]});
    if (!check.read || check.table !== target || (await read(run, check.sql+" LIMIT 1")).numRows)
      throw unsupported("Multiple source rows match a MERGE target.");
  }
  return rows.filter(row=>!duplicates.has(row[0]!)).map(([id,v])=>merge![8] ?
    `UPDATE ${target} SET ${names[1]}=${v} WHERE ID=${id}` :
    `DELETE FROM ${target} WHERE ID=${id}`);
}
