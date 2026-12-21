import { expect, it, vi, afterEach } from "vitest";
import { Harness, errorCode, standardSetup } from "./harness";
import type { AuditEvent } from "../src/audit";
import { stageFiles } from "../src/account/stage";
import type { StagePlan } from "../src/core/types";

const stage = {
  STAGE_ENDPOINT: "https://storage.test",
  STAGE_BUCKET: "demo",
  STAGE_ACCESS_KEY_ID: "internal",
  STAGE_SECRET_ACCESS_KEY: "local-test",
  STAGE_ENCRYPTION_KEY: "2a".repeat(32),
};
const ddl =
  "CREATE STAGE ext URL='s3://external/dir' CREDENTIALS=(AWS_KEY_ID='test-id-marker' AWS_SECRET_KEY='hidden-value' AWS_TOKEN='hidden-session')";
const listing = "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";
const setup = "USE ROLE ACCOUNTADMIN; CREATE DATABASE D; CREATE SCHEMA D.S; USE SCHEMA D.S";
afterEach(() => vi.unstubAllGlobals());

it("seals credentials before journal replication and redacts both audit phases, even on invalid syntax", async () => {
  const events: AuditEvent[] = [];
  const config = { ...stage };
  const h = new Harness({
    stage: config,
    beginAudit: async (e) => {
      events.push(structuredClone(e));
      return { ok: null };
    },
    audit: async (es) => {
      events.push(...structuredClone(es));
      return { ok: null };
    },
  });
  const admin = await h.open("ADMIN");
  await h.all(admin, setup);
  await h.ok(admin, ddl);
  await h.ok(admin, "ALTER STAGE ext SET CREDENTIALS=(AWS_KEY_ID='test-id-marker' AWS_SECRET_KEY='new-hidden-value')");
  expect(await errorCode(await h.sql(admin, ddl.replace("'hidden-value'", "hidden_value")))).toBe("SYNTAX_ERROR");
  const trace = JSON.stringify([
    events,
    h.log.read(0, 100),
    await (await h.ok(admin, "DESC STAGE ext")).json(),
    await (await h.ok(admin, "SHOW STAGES")).json(),
  ]);
  expect(trace).not.toMatch(/test-id-marker|hidden[-_]value|hidden-session/);
  expect(events.filter((e) => e.query_text === "[REDACTED]").length).toBeGreaterThanOrEqual(5);
  h.restartAccount();
  const fetch = vi.fn(async (req: Request) => {
    expect(req.headers.get("authorization")).toContain("Credential=test-id-marker/");
    expect(new URL(req.url).searchParams.get("prefix")).toBe("dir/");
    return new Response(listing);
  });
  vi.stubGlobal("fetch", fetch);
  await h.ok(admin, "LIST @ext");
  config.STAGE_ENCRYPTION_KEY = "ab".repeat(32);
  expect(await errorCode(await h.sql(admin, "LIST @ext"))).toBe("INTERNAL_ERROR");
  expect(fetch).toHaveBeenCalledTimes(1);
});

it("does not persist unsealed credentials without a configured key", async () => {
  const h = new Harness();
  const admin = await h.open("ADMIN");
  await h.all(admin, setup);
  const head = h.log.head();
  expect(await errorCode(await h.sql(admin, ddl))).toBe("INTERNAL_ERROR");
  expect(h.log.head()).toBe(head);
});

it("binds the signing method, prefix and expiry, checks token scope and excludes non-CLI responses", async () => {
  const h = new Harness({ stage });
  const admin = await h.open("ADMIN");
  await h.all(admin, setup + "; CREATE STAGE st");
  const entry = h.log.read(0, 100).find((e) => e.type === "execute");
  if (entry?.type !== "execute") throw Error();
  const put = "PUT 'file:///tmp/a b.csv' @st/dir";
  const get = "GET @st/dir/'a b.csv' file:///tmp/";
  expect(await errorCode(await h.sql(admin, get))).toBe("FEATURE_NOT_SUPPORTED");
  for (const sql of [put, "REMOVE @st"]) {
    await expect(h.account.execute(entry.session, sql, ["read"])).rejects.toMatchObject({
      code: "INSUFFICIENT_PRIVILEGES",
    });
  }
  const ticket = async (sql: string) => {
    const r = await h.account.execute(entry.session, sql, ["read", "write"]);
    if (r.kind !== "rows" || !r.ticket) throw Error();
    return new URL(r.ticket.url);
  };
  const up = await ticket(put);
  const down = await ticket(get);
  expect(up.pathname).toMatch(/^\/demo\/stages\/[a-f0-9]{32}\/dir\/a%20b.csv$/);
  expect(down.pathname).toEqual(up.pathname);
  expect(up.searchParams.get("X-Amz-Expires")).toBe("900");
  expect(up.searchParams.get("X-Amz-SignedHeaders")).toContain("if-none-match");
  expect(up.searchParams.get("X-Amz-Signature")).not.toEqual(down.searchParams.get("X-Amz-Signature"));
  expect(JSON.stringify(h.log.read(0, 100))).not.toContain("X-Amz-");
  await h.ok(admin, "CREATE OR REPLACE STAGE st");
  expect((await ticket(get)).pathname).not.toEqual(up.pathname);
});

it("rechecks the stage after listing before a delete and rejects incomplete pages", async () => {
  const plan: StagePlan = {
    id: "abc",
    version: 1,
    path: "",
    action: "Remove",
    local: null,
    overwrite: false,
    pattern: null,
    sealed: null,
    url: null,
  };
  let version = 1;
  const fetch = vi.fn(async () => {
    version++;
    return new Response(
      listing.replace(
        "</ListBucketResult>",
        "<Contents><Key>stages/abc/x</Key><Size>1</Size><ETag>etag</ETag></Contents></ListBucketResult>",
      ),
    );
  });
  vi.stubGlobal("fetch", fetch);
  await expect(
    stageFiles(
      stage,
      () => ({ ...plan, version }),
      () => [],
    ),
  ).rejects.toMatchObject({ code: "CATALOG_VERSION_CHANGED" });
  expect(fetch).toHaveBeenCalledTimes(1);
  fetch.mockImplementation(async () => new Response(listing.replace("false", "true")));
  await expect(
    stageFiles(
      stage,
      () => plan,
      () => [],
    ),
  ).rejects.toMatchObject({ code: "INTERNAL_ERROR" });
  expect(fetch).toHaveBeenCalledTimes(2);
});

it("validates inline formats, named formats and ALTER without changing a stage's class", async () => {
  const h = new Harness({ stage });
  const admin = await h.open("ADMIN");
  await h.all(
    admin,
    setup +
      "; CREATE FILE FORMAT F TYPE=CSV; CREATE STAGE x FILE_FORMAT=(FORMAT_NAME='D.S.F'); ALTER STAGE x SET FILE_FORMAT=(TYPE=JSON STRIP_OUTER_ARRAY=TRUE)",
  );
  expect(await (await h.ok(admin, "DESC STAGE x")).text()).toContain("STRIP_OUTER_ARRAY");
  for (const sql of [
    "ALTER FILE FORMAT F SET TYPE=PARQUET",
    "CREATE FILE FORMAT P TYPE=JSON SKIP_HEADER=5",
    "ALTER STAGE x SET CREDENTIALS=(AWS_KEY_ID='x' AWS_SECRET_KEY='y')",
    "LIST @x PATTERN='['",
  ]) {
    expect(await errorCode(await h.sql(admin, sql))).toBe("INVALID_PARAMETER_VALUE");
  }
  await h.all(admin, "CREATE STAGE IF NOT EXISTS x; DROP STAGE IF EXISTS x; DROP FILE FORMAT IF EXISTS F");
});

it("a revoke between listing and removal prevents the first DELETE", async () => {
  const h = new Harness({ stage });
  const { admin, alice } = await standardSetup(h);
  await h.all(admin, "CREATE STAGE st; GRANT READ ON STAGE st TO ROLE analyst; GRANT WRITE ON STAGE st TO ROLE analyst");
  const requests: string[] = [];
  vi.stubGlobal("fetch", async (req: Request) => {
    requests.push(req.method);
    const key = new URL(req.url).searchParams.get("prefix") + "a.csv";
    await h.ok(admin, "REVOKE WRITE ON STAGE st FROM ROLE analyst");
    return new Response(
      listing.replace("</ListBucketResult>", "<Contents><Key>" + key +
        "</Key><Size>1</Size><ETag>etag</ETag></Contents></ListBucketResult>"),
    );
  });
  expect(await errorCode(await h.sql(alice, "REMOVE @st"))).toBe("INSUFFICIENT_PRIVILEGES");
  expect(requests).toEqual(["GET"]);
});
