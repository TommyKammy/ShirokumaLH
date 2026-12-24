import { AwsClient } from "aws4fetch";
import { SaxesParser } from "saxes";
import type { CopyBatch, CopyRead, ExportPlan, ResultSet, StageCredentials, StagePlan, StageQueryPlan, StageSource } from "../core/types";
import { CoreFailure, edgeError } from "../core/wasm";

export interface StageEnv {
  STAGE_ENDPOINT?: string;
  STAGE_REGION?: string;
  STAGE_BUCKET?: string;
  STAGE_ACCESS_KEY_ID?: string;
  STAGE_SECRET_ACCESS_KEY?: string;
  STAGE_ENCRYPTION_KEY?: string;
  STORAGE_INTEGRATION_ENDPOINT?: string;
  INTEGRATION_ENDPOINT?: string;
  STAGE_INTEGRATION_ENDPOINT?: string;
  STORAGE_INTEGRATION_REGION?: string;
  INTEGRATION_REGION?: string;
  STORAGE_INTEGRATION_ACCESS_KEY_ID?: string;
  INTEGRATION_ACCESS_KEY_ID?: string;
  STORAGE_INTEGRATION_SECRET_ACCESS_KEY?: string;
  INTEGRATION_SECRET_ACCESS_KEY?: string;
}

// Pass only stage settings to the account service, never the whole environment.
export function stageEnv(env: StageEnv): StageEnv {
  const stage: StageEnv = {};
  for (const k of [
    "STAGE_ENDPOINT",
    "STAGE_BUCKET",
    "STAGE_REGION",
    "STAGE_ACCESS_KEY_ID",
    "STAGE_SECRET_ACCESS_KEY",
    "STAGE_ENCRYPTION_KEY",
    "STORAGE_INTEGRATION_ENDPOINT",
    "INTEGRATION_ENDPOINT",
    "STAGE_INTEGRATION_ENDPOINT",
    "STORAGE_INTEGRATION_REGION",
    "INTEGRATION_REGION",
    "STORAGE_INTEGRATION_ACCESS_KEY_ID",
    "INTEGRATION_ACCESS_KEY_ID",
    "STORAGE_INTEGRATION_SECRET_ACCESS_KEY",
    "INTEGRATION_SECRET_ACCESS_KEY",
  ] as const) {
    if (env[k]) stage[k] = env[k];
  }
  return stage;
}

export interface Ticket {
  method: "PUT" | "GET";
  url: string;
  overwrite: boolean;
  name: string;
}

const encoder = new TextEncoder();
const unavailable = () => edgeError("INTERNAL_ERROR", "Stage storage is unavailable. Check the stage configuration.");
const invalid = () => edgeError("INVALID_PARAMETER_VALUE", "Invalid stage location or file name.");

function keyBytes(env?: StageEnv) {
  const hex = env?.STAGE_ENCRYPTION_KEY;
  if (!hex || !/^[0-9a-f]{64}$/i.test(hex)) throw unavailable();
  return Uint8Array.from(hex.match(/../g)!, (x) => parseInt(x, 16));
}

function cipher(env?: StageEnv) {
  return crypto.subtle.importKey("raw", keyBytes(env), "AES-GCM", false, ["encrypt", "decrypt"]);
}

// Only the parser identifies the credential span. A keyed request fingerprint
// preserves operation-ID retries despite a fresh nonce on each sealing.
export async function sealCredentials(env: StageEnv | undefined, data: StageCredentials, sql: string) {
  const bytes = encoder.encode(JSON.stringify(data.values));
  if (bytes.length > 11000) throw edgeError("INVALID_PARAMETER_VALUE", "Stage credentials too large.");
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const encrypted = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, await cipher(env), bytes);
  const sealed = btoa(String.fromCharCode(...iv, ...new Uint8Array(encrypted)));
  const material = await crypto.subtle.importKey("raw", keyBytes(env), "HKDF", false, ["deriveKey"]);
  const hmac = await crypto.subtle.deriveKey(
    { name: "HKDF", hash: "SHA-256", salt: new Uint8Array(), info: encoder.encode("stage-operation-v1") },
    material,
    { name: "HMAC", hash: "SHA-256", length: 256 },
    false,
    ["sign"],
  );
  const fingerprint = await crypto.subtle.sign("HMAC", hmac, encoder.encode(sql));
  const id = btoa(String.fromCharCode(...new Uint8Array(fingerprint)));
  return data.before + "(AWS_KEY_ID='v1:" + id + "' AWS_SECRET_KEY='" + sealed + "')" + data.after;
}

async function open(env: StageEnv, sealed: string): Promise<StageCredentials["values"]> {
  const bytes = Uint8Array.from(atob(sealed), (c) => c.charCodeAt(0));
  const plain = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: bytes.slice(0, 12) },
    await cipher(env),
    bytes.slice(12),
  );
  return JSON.parse(new TextDecoder().decode(plain));
}

type Item = { key: string; size: number; etag: string; modified: string };

// S3 ListObjectsV2. Never accept a truncated or malformed page as a complete list.
function page(xml: string) {
  const parser = new SaxesParser();
  const items: Item[] = [];
  let field = "",
    token = "",
    truncated = "",
    root = false;
  let item: Item | undefined;
  parser.on("doctype", () => {
    throw unavailable();
  });
  parser.on("opentag", (tag) => {
    field = "";
    if (tag.name === "ListBucketResult") root = true;
    if (tag.name === "Contents") item = { key: "", size: NaN, etag: "", modified: "" };
  });
  parser.on("text", (text) => {
    field += text;
  });
  parser.on("closetag", (tag) => {
    if (tag.name === "NextContinuationToken") token = field;
    if (tag.name === "IsTruncated") truncated = field;
    if (!item) return;
    switch (tag.name) {
      case "Key":
        item.key = field;
        break;
      case "Size":
        item.size = Number(field);
        break;
      case "ETag":
        item.etag = field;
        break;
      case "LastModified":
        item.modified = field;
        break;
      case "Contents":
        if (!item.key || !Number.isSafeInteger(item.size) || !item.etag) throw unavailable();
        items.push(item);
        item = undefined;
    }
  });
  parser.write(xml).close();
  if (!root || !(truncated === "false" || (truncated === "true" && token))) throw unavailable();
  return { items, next: truncated === "true" ? token : "" };
}

function path(key: string) {
  if (/^[\/]|[\\\x00-\x1f\x7f]/.test(key) || key.split("/").some((s) => s === "." || s === "..")) throw invalid();
  return key.split("/").map(encodeURIComponent).join("/");
}

function validEndpoint(text: string): URL {
  const endpoint = new URL(text);
  if (
    endpoint.href !== endpoint.origin + "/" ||
    !(
      endpoint.protocol === "https:" ||
      (endpoint.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(endpoint.hostname))
    )
  )
    throw unavailable();
  return endpoint;
}

function integrationEndpoint(env: StageEnv) {
  return env.STORAGE_INTEGRATION_ENDPOINT || env.INTEGRATION_ENDPOINT || env.STAGE_INTEGRATION_ENDPOINT || env.STAGE_ENDPOINT;
}

function integrationSecret(env: StageEnv, kind: "ACCESS_KEY_ID" | "SECRET_ACCESS_KEY") {
  if (kind === "ACCESS_KEY_ID")
    return env.STORAGE_INTEGRATION_ACCESS_KEY_ID || env.INTEGRATION_ACCESS_KEY_ID;
  return env.STORAGE_INTEGRATION_SECRET_ACCESS_KEY || env.INTEGRATION_SECRET_ACCESS_KEY;
}

async function storagePlan(
  env: StageEnv | undefined,
  plan: { id: string; root?: string; url: string | null; sealed: string | null; integration?: boolean; path?: string },
) {
  if (!env) throw unavailable();
  const external = plan.url !== null;
  const endpoint = validEndpoint(external && plan.integration ? integrationEndpoint(env)! : env.STAGE_ENDPOINT || "");
  const [bucket, ...parts] = external ? plan.url!.slice(5).split("/") : [env.STAGE_BUCKET];
  if (!bucket || !/^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$/.test(bucket)) throw invalid();
  const directory = parts.join("/");
  const urlRoot = directory ? (directory.endsWith("/") ? directory : directory + "/") : "";
  const root = external ? urlRoot : plan.root ?? "stages/" + plan.id + "/";
  const base = endpoint.origin + "/" + bucket;
  let credentials: StageCredentials["values"] | undefined;
  let accessKeyId: string | undefined;
  let secretAccessKey: string | undefined;
  let region = env.STAGE_REGION || "auto";
  if (external && plan.integration) {
    accessKeyId = integrationSecret(env, "ACCESS_KEY_ID");
    secretAccessKey = integrationSecret(env, "SECRET_ACCESS_KEY");
    region = env.STORAGE_INTEGRATION_REGION || env.INTEGRATION_REGION || region;
  } else if (external) {
    credentials = await open(env, plan.sealed!);
    accessKeyId = credentials?.AWS_KEY_ID;
    secretAccessKey = credentials?.AWS_SECRET_KEY;
  } else {
    accessKeyId = env.STAGE_ACCESS_KEY_ID;
    secretAccessKey = env.STAGE_SECRET_ACCESS_KEY;
  }
  if (!accessKeyId || !secretAccessKey) throw unavailable();
  const client = new AwsClient({
    service: "s3",
    region,
    accessKeyId,
    secretAccessKey,
    ...(credentials?.AWS_TOKEN && { sessionToken: credentials.AWS_TOKEN }),
  });
  return { endpoint, base, root, client, external };
}

export async function stageFiles(
  env: StageEnv | undefined,
  authorize: () => StagePlan,
  match: (pattern: string, keys: string[]) => boolean[],
  reserved?: CopyBatch,
): Promise<{ rows: ResultSet; ticket?: Ticket; selection?: CopyBatch; read?: CopyRead }> {
  const plan = authorize();
  const recheck = () => {
    const live = authorize();
    if (
      live.id !== plan.id ||
      live.version !== plan.version ||
      live.revision !== plan.revision ||
      live.root !== plan.root ||
      (live.integration ?? false) !== (plan.integration ?? false) ||
      live.copy?.stamp !== plan.copy?.stamp
    )
      throw edgeError("CATALOG_VERSION_CHANGED", "Stage changed during the operation.");
  };
  let deleting = false;
  try {
    const { base, root, client } = await storagePlan(env, plan);
    const prefix = root + plan.path;
    // Sign only after the account has durably reserved the immutable selection.
    // The journal stores an unsigned location, not the expiring URL.
    const location = (name: string) => base + "/" + path(root + name);
    if (reserved) {
      if (!plan.copy || plan.copy.stamp !== reserved.stamp) throw invalid();
      const { options, match_by, on_error, columns } = plan.copy;
      const sources: CopyRead["sources"] = [];
      for (const file of reserved.files) {
        if (file.location !== location(file.name) || !file.name.startsWith(plan.path)) throw invalid();
        const signed = await client.sign(file.location + "?X-Amz-Expires=900", {
          method: "GET",
          headers: { "if-match": file.etag },
          aws: { signQuery: true },
        });
        sources.push({ file, url: signed.url });
      }
      recheck();
      return { rows: { columns: [], rows: [] }, read: { sources, options, match_by, on_error, columns } };
    }
    if (plan.action === "Put" || plan.action === "Get") {
      const put = plan.action === "Put";
      const name = (put ? plan.local! : plan.path).split("/").pop()!;
      if (!name || /[?#%]/.test(name)) throw invalid();
      const key = put ? prefix + (prefix.endsWith("/") ? "" : "/") + name : prefix;
      if (encoder.encode(key).length > 1024) throw invalid();
      const method = put ? "PUT" : "GET";
      const signed = await client.sign(base + "/" + path(key) + "?X-Amz-Expires=900", {
        method,
        aws: { signQuery: true },
        ...(put && !plan.overwrite && { headers: { "if-none-match": "*" } }),
      });
      recheck();
      return { ticket: { method, url: signed.url, name, overwrite: plan.overwrite }, rows: { columns: [], rows: [] } };
    }

    const remove = plan.action === "Remove";
    const items: Item[] = [];
    let token = "";
    let total = 0;
    if (plan.pattern !== null) match(plan.pattern, []);
    do {
      const url = new URL(base);
      url.searchParams.set("list-type", "2");
      url.searchParams.set("prefix", prefix);
      if (token) url.searchParams.set("continuation-token", token);
      const request = await client.sign(url, { redirect: "manual" });
      recheck();
      const res = await fetch(request);
      if (!res.ok) {
        await res.body?.cancel();
        throw unavailable();
      }
      const p = page(await res.text());
      total += p.items.length;
      if (total > 10000 || (p.next && (!p.items.length || token === p.next)))
        throw edgeError("RESOURCE_LIMIT_EXCEEDED", "Narrow the stage prefix.");
      token = p.next;
      const keys = p.items.map((i) => {
        if (!i.key.startsWith(prefix)) throw unavailable();
        path(i.key);
        return i.key.slice(root.length);
      });
      const selected = plan.pattern === null ? null : match(plan.pattern, keys);
      p.items.forEach((i, n) => {
        if (!selected || selected[n]) items.push(i);
      });
    } while (token);
    if (plan.copy) {
      const { stamp, files } = plan.copy;
      const requested = new Set(files.map((f) => plan.path + (plan.path && !plan.path.endsWith("/") ? "/" : "") + f));
      const selected = items.flatMap((i) => {
        const name = i.key.slice(root.length);
        if (name.endsWith("/") || (files.length && !requested.delete(name))) return [];
        return [{ name, size: i.size, etag: i.etag, location: location(name) }];
      });
      if (requested.size) throw edgeError("OBJECT_NOT_FOUND", "Requested COPY file not found.");
      if (selected.length > 1000) throw edgeError("RESOURCE_LIMIT_EXCEEDED", "Select at most 1000 files per COPY.");
      recheck();
      return { rows: { columns: [], rows: [] }, selection: { stamp, files: selected } };
    }
    const rows: ResultSet = {
      columns: remove
        ? [
            { name: "name", type: "text" },
            { name: "status", type: "text" },
          ]
        : [
            { name: "name", type: "text" },
            { name: "size", type: "int" },
            { name: "etag", type: "text" },
            { name: "last_modified", type: "text" },
          ],
      rows: [],
    };
    for (const i of items) {
      const name = i.key.slice(root.length);
      if (!remove) rows.rows.push([name, i.size, i.etag, i.modified]);
      else {
        const request = await client.sign(base + "/" + path(i.key), {
          method: "DELETE",
          redirect: "manual",
          headers: { "if-match": i.etag },
        });
        recheck();
        deleting = true;
        const res = await fetch(request);
        await res.body?.cancel();
        if (!res.ok) throw edgeError("OPERATION_OUTCOME_UNKNOWN", "Check LIST before retrying REMOVE.");
        rows.rows.push([name, "REMOVED"]);
      }
    }
    recheck();
    return { rows };
  } catch (e) {
    if (deleting) throw edgeError("OPERATION_OUTCOME_UNKNOWN", "Check LIST before retrying REMOVE.");
    if (e instanceof CoreFailure) throw e;
    throw unavailable();
  }
}

export async function stageSelectSources(
  env: StageEnv | undefined,
  authorize: () => StageQueryPlan,
): Promise<{ plan: StageQueryPlan; sources: StageSource[] }> {
  const plan = authorize();
  const recheck = () => {
    const live = authorize();
    if (
      live.id !== plan.id ||
      live.version !== plan.version ||
      live.revision !== plan.revision ||
      live.root !== plan.root ||
      live.integration !== plan.integration
    )
      throw edgeError("CATALOG_VERSION_CHANGED", "Stage changed during the query.");
  };
  try {
    const { base, root, client } = await storagePlan(env, plan);
    const want = root + plan.path;
    const exact = plan.path && !plan.path.endsWith("/") ? want : null;
    const dir = want.endsWith("/") ? want : want + "/";
    const items: Item[] = [];
    let token = "";
    let total = 0;
    do {
      const url = new URL(base);
      url.searchParams.set("list-type", "2");
      url.searchParams.set("prefix", want);
      if (token) url.searchParams.set("continuation-token", token);
      const request = await client.sign(url, { redirect: "manual" });
      recheck();
      const res = await fetch(request);
      if (!res.ok) {
        await res.body?.cancel();
        throw unavailable();
      }
      const p = page(await res.text());
      total += p.items.length;
      if (total > 10000 || (p.next && (!p.items.length || token === p.next)))
        throw edgeError("RESOURCE_LIMIT_EXCEEDED", "Narrow the stage prefix.");
      token = p.next;
      for (const i of p.items) {
        if (!i.key.startsWith(root)) throw unavailable();
        path(i.key);
        if (i.key === exact || i.key.startsWith(dir)) items.push(i);
      }
    } while (token);
    const sources: StageSource[] = [];
    for (const i of items) {
      if (i.key.endsWith("/")) continue;
      const name = i.key.slice(root.length);
      const location = base + "/" + path(i.key);
      const signed = await client.sign(location + "?X-Amz-Expires=900", {
        method: "GET",
        aws: { signQuery: true },
      });
      sources.push({
        file: { name, location, etag: i.etag, size: i.size },
        url: signed.url,
      });
    }
    recheck();
    return { plan, sources };
  } catch (e) {
    if (e instanceof CoreFailure) throw e;
    throw unavailable();
  }
}

export async function stageWriteExport(
  env: StageEnv | undefined,
  plan: ExportPlan,
  bytes: Uint8Array,
  reauthorize: () => ExportPlan,
): Promise<void> {
  const unknown = () => edgeError("OPERATION_OUTCOME_UNKNOWN", "The export result could not be confirmed. Check stage LIST before retrying.");
  try {
    const endpoint = validEndpoint(env?.STAGE_ENDPOINT || "");
    if (!env?.STAGE_BUCKET || !/^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$/.test(env.STAGE_BUCKET)) throw invalid();
    if (!plan.root.startsWith("stages/") || !plan.root.endsWith("/")) throw invalid();
    if (!env.STAGE_ACCESS_KEY_ID || !env.STAGE_SECRET_ACCESS_KEY) throw unavailable();
    const client = new AwsClient({
      service: "s3",
      region: env.STAGE_REGION || "auto",
      accessKeyId: env.STAGE_ACCESS_KEY_ID,
      secretAccessKey: env.STAGE_SECRET_ACCESS_KEY,
    });
    const key = plan.root + plan.file;
    if (encoder.encode(key).length > 1024) throw invalid();
    const location = endpoint.origin + "/" + env.STAGE_BUCKET + "/" + path(key);
    const signed = await client.sign(location, {
      method: "PUT",
      headers: { "if-none-match": "*", "content-type": "text/csv" },
      body: bytes as unknown as BodyInit,
    });
    const live = reauthorize();
    if (live.revision !== plan.revision || live.stage_id !== plan.stage_id || live.root !== plan.root || live.file !== plan.file)
      throw edgeError("CATALOG_VERSION_CHANGED", "Stage changed during export.");
    let res: Response;
    try {
      res = await fetch(signed, { redirect: "manual" });
    } catch {
      // The request may have reached storage before the connection failed.
      throw unknown();
    }
    await res.body?.cancel().catch(() => {});
    if (res.status === 412) {
      // A lost success reply left an identical file behind. Any other
      // pre-existing file is an implicit overwrite, which export never allows.
      let checkUrl: string;
      try {
        const check = await client.sign(location + "?X-Amz-Expires=900", {
          method: "GET",
          aws: { signQuery: true },
        });
        checkUrl = check.url;
      } catch {
        throw unknown();
      }
      let existing: Response;
      try {
        existing = await fetch(checkUrl, { redirect: "manual" });
      } catch {
        throw unknown();
      }
      if (!existing.ok) {
        await existing.body?.cancel().catch(() => {});
        throw unknown();
      }
      let previous: Uint8Array;
      try {
        previous = new Uint8Array(await existing.arrayBuffer());
      } catch {
        throw unknown();
      }
      const same = previous.length === bytes.length &&
        previous.every((value, index) => value === bytes[index]);
      if (!same) throw edgeError("OBJECT_ALREADY_EXISTS", "The export file already exists.");
      return;
    }
    if (res.status >= 400 && res.status < 500 && ![408, 409, 429].includes(res.status)) {
      // A definite rejection (for example bad credentials) means nothing was written.
      throw edgeError("INTERNAL_ERROR", "Stage storage rejected the export write.");
    }
    if (!res.ok) throw unknown();
  } catch (e) {
    if (e instanceof CoreFailure) throw e;
    throw unavailable();
  }
}
