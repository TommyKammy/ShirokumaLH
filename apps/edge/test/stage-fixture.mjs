import assert from "node:assert/strict";
import { promisify } from "node:util";
import { execFile, execFileSync } from "node:child_process";
import { mkdirSync } from "node:fs";
import { tableFromIPC } from "apache-arrow";
import { AwsClient } from "aws4fetch";

const [port, target, work] = process.argv.slice(2);
const { State } = await import(work + "/state.mjs");
const origin = "http://localhost:" + port;
const {
  STAGE_ENDPOINT: endpoint,
  STAGE_REGION: region,
  STAGE_BUCKET: bucket,
  STAGE_ACCESS_KEY_ID: accessKeyId,
  STAGE_SECRET_ACCESS_KEY: secretAccessKey,
} = process.env;
assert.equal(endpoint, "http://localhost:8333");
assert.match(bucket, /^stage-test-[a-f0-9]{20}$/);
const storage = new AwsClient({ accessKeyId, secretAccessKey, service: "s3", region, retries: 0 });
const base = endpoint + "/" + bucket;
const home = work + "/" + target + "-cli";
const path = home + "/payload.bin";
const out = home + "/out";
async function post(route, body, token) {
  const r = await fetch(origin + route, {
    method: "POST",
    body: JSON.stringify(body),
    headers: {
      "content-type": "application/json",
      origin,
      "x-shirokuma-client": "CLI",
      ...(token && { authorization: "Bearer " + token }),
    },
  });
  if (!r.ok) {
    const { code, message } = await r.json();
    throw Error((code || "HTTP " + r.status) + " " + message);
  }
  const queryId = r.headers.get("x-shirokuma-query-id");
  if (r.headers.get("content-type")?.includes("application/json")) return { ...(await r.json()), queryId };
  const table = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
  return {
    queryId,
    rows: Array.from({ length: table.numRows }, (_, i) =>
      table.schema.fields.map((_, j) => {
        const v = table.getChildAt(j).get(i);
        return typeof v === "bigint" ? v.toString() : v;
      }),
    ),
  };
}
const login = async (user) => (await post("/v1/sessions", { user })).token;
const admin = await login("ADMIN");
const query = (sql, token = admin, operation_id) => post("/v1/sql", { sql, operation_id }, token);
async function run(...commands) {
  for (const sql of commands) await query(sql);
}
const state = new State(origin, home);
state.save(admin, Date.now() + 3600000);
state.close();
mkdirSync(out);
function command(sql) {
  return [
    process.execPath,
    ["../cli/dist/cli.mjs", "--format", "json", "-e", sql],
    {
      env: { SHIROKUMALH_URL: origin, SHIROKUMALH_HOME: home, NODE_NO_WARNINGS: "1" },
      encoding: "utf8",
      stdio: "pipe",
    },
  ];
}
export async function cliAsync(sql) {
  const { stdout } = await promisify(execFile)(...command(sql));
  const result = JSON.parse(stdout);
  assert.ok(result.operation_id && result.query_id);
  return result.rows;
}
function cli(sql) {
  const output = execFileSync(...command(sql));
  assert.ok(!output.includes("X-Amz-"));
  return JSON.parse(output).rows;
}
export {
  admin,
  query,
  run,
  cli,
  home,
  path,
  out,
  storage,
  base,
  endpoint,
  accessKeyId,
  secretAccessKey,
  login,
  target,
};
