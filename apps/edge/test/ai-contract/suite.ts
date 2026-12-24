import type { AccountService, AiInvokeRequest } from "../../src/account/service";

// Black-box contract checks for docs/spec/ai-governance.md §4 and §9.14.
// Shared by the local-only native and Worker test entries. Only fixed inputs.
export type AiContractAction = "run" | "afterRestart";

const PROMPT = "SYNTHETIC_AI_CONTRACT_PROMPT_DO_NOT_LEAK_7f3a";
const REPLY = "SYNTHETIC_AI_CONTRACT_REPLY_91c2";
const PRIVATE_ERROR = "SYNTHETIC_AI_CONTRACT_PRIVATE_PROVIDER_ERROR_DO_NOT_LEAK_4d8e";
const QUERY_ID = "00000000-0000-4000-8000-000000000021";
const MODEL = "AI_CONTRACT_MODEL";
const ADAPTER_MODEL = "contract-complete-v1";
const ROUTE = "ai-contract-route";
const PRICING_VERSION = "contract-v1";
const HISTORY_SQL = "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY";
const COLUMNS = [
  "ATTEMPT_ID", "REQUEST_ID", "QUERY_ID", "USER_ID", "PRIMARY_ROLE_ID",
  "CALLER", "MODEL_ID", "PURPOSE", "ROUTE", "AT", "STATE",
  "INPUT_TOKENS", "OUTPUT_TOKENS", "NEURONS_USED", "RESERVED_MICROS",
  "ESTIMATED_MICROS", "PRICING_VERSION", "ERROR_CODE",
];

type SqlRows = { columns: string[]; types: Record<string, string>; rows: unknown[][] };
type HistoryRow = Record<string, unknown>;

function check(condition: unknown, message: string): void {
  if (!condition) throw new Error(message);
}

function codeOf(error: unknown): string {
  if (typeof error === "object" && error !== null) {
    const value = error as { code?: unknown; body?: { code?: unknown } };
    if (typeof value.code === "string") return value.code;
    if (typeof value.body?.code === "string") return value.body.code;
  }
  return "UNKNOWN";
}

function errorText(error: unknown): string {
  const parts: string[] = [];
  if (error instanceof Error) parts.push(error.message);
  try {
    parts.push(JSON.stringify(error) ?? String(error));
  } catch {
    parts.push(String(error));
  }
  return parts.join(" ");
}

async function sql(account: AccountService, session: string, statement: string): Promise<SqlRows> {
  const result = await account.execute(session, statement);
  if (result.kind !== "rows") throw new Error(`expected rows result for ${statement}`);
  const columns = result.rows.columns.map((column) => String(column.name).toUpperCase());
  const types: Record<string, string> = {};
  result.rows.columns.forEach((column) => {
    types[String(column.name).toUpperCase()] = String(column.type);
  });
  return {
    columns,
    types,
    rows: result.rows.rows as unknown[][],
  };
}

function invoke(account: AccountService, session: string, deadlineMs: number, queryId?: string): Promise<string> {
  const request: AiInvokeRequest = {
    model: MODEL,
    caller: "SQL",
    purpose: "COMPLETE",
    text: PROMPT,
    deadlineMs,
    ...(queryId === undefined ? {} : { queryId }),
  };
  return account.invokeAi(session, request);
}

async function expectRejected(
  work: Promise<unknown>,
  allowedCodes: string[] | null,
  label: string,
  forbidden: string[],
): Promise<string> {
  let rejected = false;
  let caught: unknown;
  try {
    await work;
  } catch (error) {
    rejected = true;
    caught = error;
  }
  check(rejected, `${label}: expected rejection`);
  const code = codeOf(caught);
  check(code !== "UNKNOWN", `${label}: rejection had no error code`);
  if (allowedCodes !== null) {
    check(allowedCodes.includes(code), `${label}: unexpected code ${code}`);
  }
  const text = errorText(caught);
  for (const value of forbidden) check(!text.includes(value), `${label}: rejection leaked input`);
  return code;
}

async function history(account: AccountService, session: string): Promise<{ columns: string[]; rows: HistoryRow[] }> {
  const result = await sql(account, session, HISTORY_SQL);
  const sorted = result.columns.slice().sort();
  check(sorted.join(",") === COLUMNS.slice().sort().join(","), `unexpected history columns: ${result.columns.join(",")}`);
  const expectedTypes: Record<string, string> = {
    AT: "timestamp",
    INPUT_TOKENS: "int",
    OUTPUT_TOKENS: "int",
    NEURONS_USED: "int",
    RESERVED_MICROS: "int",
    ESTIMATED_MICROS: "int",
  };
  for (const [name, type] of Object.entries(expectedTypes)) {
    check(result.types[name] === type, `history ${name} column type is ${result.types[name]}, expected ${type}`);
  }
  for (const row of result.rows) check(row.length === result.columns.length, "history row width mismatch");
  const rows = result.rows.map((values) => {
    const row: HistoryRow = {};
    result.columns.forEach((column, index) => {
      row[column] = values[index];
    });
    return row;
  });
  for (const row of rows) {
    check(
      typeof row.AT === "number" && Number.isSafeInteger(row.AT) && row.AT > 0 && row.AT % 1000 === 0,
      "history AT must be integer microseconds",
    );
    for (const key of ["INPUT_TOKENS", "OUTPUT_TOKENS", "NEURONS_USED", "ESTIMATED_MICROS"]) {
      const value = row[key];
      check(
        value === null || (typeof value === "number" && Number.isSafeInteger(value) && value >= 0),
        `history ${key} must be a non-negative integer or null`,
      );
    }
    check(
      typeof row.RESERVED_MICROS === "number" &&
        Number.isSafeInteger(row.RESERVED_MICROS) &&
        row.RESERVED_MICROS >= 0,
      "history RESERVED_MICROS must be a non-negative integer",
    );
  }
  return { columns: sorted, rows };
}

function openAdmin(account: AccountService): string {
  const session = crypto.randomUUID();
  const info = account.openSession(session, "ADMIN");
  check(info.user === "ADMIN", `unexpected admin user: ${String(info.user)}`);
  check(info.role === "ACCOUNTADMIN", `expected default role ACCOUNTADMIN, got ${String(info.role)}`);
  return session;
}

function checkDescribe(describe: SqlRows, token: string): void {
  check(describe.rows.length > 0, "DESCRIBE AI MODEL returned no rows");
  const text = JSON.stringify(describe);
  for (const expected of ["MODEL_NAME", ADAPTER_MODEL, "PURPOSES", "COMPLETE"]) {
    check(text.includes(`"${expected}"`), `DESCRIBE AI MODEL missing ${expected}`);
  }
  check(!text.includes(token), "DESCRIBE leaked the route token");
}

function checkSuccessRow(row: HistoryRow): void {
  check(row.STATE === "SUCCEEDED", "success row state");
  check(row.CALLER === "SQL", "success row caller");
  check(row.PURPOSE === "COMPLETE", "success row purpose");
  check(row.ROUTE === ROUTE, "success row route");
  check(row.PRICING_VERSION === PRICING_VERSION, "success row pricing version");
  check(row.MODEL_ID !== null && row.MODEL_ID !== undefined, "success row model id");
  check(row.RESERVED_MICROS === 2, "success row reserved micros");
  check(row.ESTIMATED_MICROS === 1, "success row estimated micros");
  check(row.INPUT_TOKENS === 10, "success row input tokens");
  check(row.OUTPUT_TOKENS === 5, "success row output tokens");
  check(row.ERROR_CODE === null, "success row error code");
}

function checkHistoryClean(rows: HistoryRow[], forbidden: string[]): void {
  const raw = JSON.stringify(rows);
  for (const value of forbidden) check(!raw.includes(value), "history leaked input, output, or secret");
}

async function runMain(account: AccountService, token: string): Promise<Record<string, unknown>> {
  const forbidden = [PROMPT, REPLY, token];
  const admin = openAdmin(account);
  await sql(account, admin, "USE SECONDARY ROLES NONE");
  await sql(account, admin, "GRANT CREATE AI MODEL ON ACCOUNT TO ROLE ACCOUNTADMIN");
  await expectRejected(
    sql(account, admin, "CREATE AI MODEL AI_CONTRACT_DISALLOWED MODEL_NAME = 'not-allowlisted-v1' PURPOSES = (COMPLETE)"),
    ["AI_DATA_SCOPE_VIOLATION"],
    "create-allowlist",
    forbidden,
  );
  const afterBadCreate = await sql(account, admin, "SHOW AI MODELS");
  check(!JSON.stringify(afterBadCreate).includes("AI_CONTRACT_DISALLOWED"), "disallowed model was created");
  const emptyHistory = await history(account, admin);
  check(emptyHistory.rows.length === 0, "failed CREATE AI MODEL added history");

  await sql(account, admin,
    `CREATE AI MODEL ${MODEL} MODEL_NAME = '${ADAPTER_MODEL}' PURPOSES = (COMPLETE)`);

  const show = await sql(account, admin, "SHOW AI MODELS");
  const showText = JSON.stringify(show);
  check(showText.includes(MODEL), "SHOW AI MODELS did not include the model");
  check(!showText.includes(token), "SHOW AI MODELS leaked the route token");
  const describe = await sql(account, admin, `DESCRIBE AI MODEL ${MODEL}`);
  checkDescribe(describe, token);

  const deadline = Date.now() + 20_000;
  await expectRejected(invoke(account, admin, deadline), ["AI_UNAVAILABLE"], "disabled", forbidden);
  await sql(account, admin, "ALTER ACCOUNT SET AI_ENABLED=TRUE");
  await expectRejected(invoke(account, admin, deadline), ["AI_DATA_SCOPE_VIOLATION"], "metadata-only", forbidden);
  await sql(account, admin, "ALTER ACCOUNT SET AI_DATA_SCOPE='MASKED_DATA'");

  const first = await invoke(account, admin, deadline);
  check(first === REPLY, `unexpected AI reply: ${first}`);

  await sql(account, admin, "CREATE ROLE AI_CONTRACT_ROLE");
  await sql(account, admin, "GRANT ROLE AI_CONTRACT_ROLE TO USER ADMIN");
  await sql(account, admin, "USE ROLE AI_CONTRACT_ROLE");
  const hiddenShow = await sql(account, admin, "SHOW AI MODELS");
  check(!JSON.stringify(hiddenShow).includes(MODEL), "role without USAGE saw the model");
  await expectRejected(
    invoke(account, admin, deadline),
    ["OBJECT_NOT_FOUND"],
    "role-before-grant",
    forbidden,
  );
  await sql(account, admin, "USE ROLE ACCOUNTADMIN");
  await sql(account, admin, `GRANT USAGE ON AI MODEL ${MODEL} TO ROLE AI_CONTRACT_ROLE`);
  await sql(account, admin, "USE ROLE AI_CONTRACT_ROLE");
  const grantedReply = await invoke(account, admin, deadline);
  check(grantedReply === REPLY, "USAGE grant did not permit invocation");
  await sql(account, admin, "USE ROLE ACCOUNTADMIN");
  await sql(account, admin, `REVOKE USAGE ON AI MODEL ${MODEL} FROM ROLE AI_CONTRACT_ROLE`);
  await sql(account, admin, "USE ROLE AI_CONTRACT_ROLE");
  await expectRejected(
    invoke(account, admin, deadline),
    ["OBJECT_NOT_FOUND"],
    "role-after-revoke",
    forbidden,
  );
  await sql(account, admin, "USE ROLE ACCOUNTADMIN");

  const concurrentDeadline = Date.now() + 20_000;
  const results = await Promise.allSettled(
    Array.from({ length: 5 }, () => invoke(account, admin, concurrentDeadline)),
  );
  const admitted = results.filter((r): r is PromiseFulfilledResult<string> => r.status === "fulfilled");
  const denied = results.filter((r): r is PromiseRejectedResult => r.status === "rejected");
  check(admitted.length === 3, `expected 3 budget-admitted calls, got ${admitted.length}`);
  check(denied.length === 2, `expected 2 budget-denied calls, got ${denied.length}`);
  for (const result of admitted) check(result.value === REPLY, "concurrent admitted call returned wrong reply");
  for (const result of denied) {
    check(codeOf(result.reason) === "RESOURCE_LIMIT_EXCEEDED", "concurrent denial code");
    const text = errorText(result.reason);
    for (const value of forbidden) check(!text.includes(value), "budget denial leaked input");
  }

  const before = await history(account, admin);
  check(before.rows.length === 11, `expected 11 history rows, got ${before.rows.length}`);
  const succeeded = before.rows.filter((row) => row.STATE === "SUCCEEDED");
  const rejected = before.rows.filter((row) => row.STATE === "REJECTED");
  check(succeeded.length === 5, `expected 5 succeeded rows, got ${succeeded.length}`);
  check(rejected.length === 6, `expected 6 rejected rows, got ${rejected.length}`);
  for (const row of succeeded) checkSuccessRow(row);
  const errors = rejected.map((row) => String(row.ERROR_CODE));
  const count = (code: string) => errors.filter((value) => value === code).length;
  check(count("AI_UNAVAILABLE") === 1, "disabled rejection audit");
  check(count("AI_DATA_SCOPE_VIOLATION") === 1, "metadata-only rejection audit");
  check(count("RESOURCE_LIMIT_EXCEEDED") === 2, "budget rejection audit");
  const roleDenied = errors.filter((value) => value === "OBJECT_NOT_FOUND").length;
  check(roleDenied === 2, "usage rejection audit");
  await expectRejected(
    account.execute(admin, HISTORY_SQL, []),
    ["INSUFFICIENT_PRIVILEGES"],
    "history-read-permission",
    forbidden,
  );
  const attempts = before.rows.map((row) => row.ATTEMPT_ID);
  const requestIds = before.rows.map((row) => row.REQUEST_ID);
  check(attempts.every((value) => typeof value === "string" && value.length > 0), "attempt IDs");
  check(new Set(attempts).size === attempts.length, "attempt IDs are not unique");
  check(requestIds.every((value) => typeof value === "string" && value.length > 0), "request IDs");
  check(new Set(requestIds).size === requestIds.length, "request IDs are not unique");
  checkHistoryClean(before.rows, forbidden);

  account.devCreateUser(admin, {
    name: "AI_CONTRACT_READER",
    subject: "AI_CONTRACT_READER",
    defaultRole: "PUBLIC",
    noSecondaryRoles: true,
  });
  const readerSession = crypto.randomUUID();
  const reader = account.openSession(readerSession, "AI_CONTRACT_READER");
  check(reader.user === "AI_CONTRACT_READER", "reader session user");
  await sql(account, readerSession, "USE SECONDARY ROLES NONE");
  const hidden = await history(account, readerSession);
  check(hidden.rows.length === 0, `reader saw ${hidden.rows.length} hidden history rows`);
  await sql(account, admin, "CREATE ROLE AI_CONTRACT_MONITOR");
  await sql(account, admin, "GRANT MONITOR USAGE ON ACCOUNT TO ROLE AI_CONTRACT_MONITOR");
  await sql(account, admin, "GRANT ROLE AI_CONTRACT_MONITOR TO USER AI_CONTRACT_READER");
  await sql(account, readerSession, "USE ROLE AI_CONTRACT_MONITOR");
  const monitored = await history(account, readerSession);
  check(monitored.rows.length === before.rows.length, "MONITOR USAGE did not see all history rows");
  check(monitored.rows.filter((row) => row.STATE === "SUCCEEDED").length === 5, "monitored history succeeded count");
  checkHistoryClean(monitored.rows, forbidden);

  return {
    phase: "run",
    columns: before.columns,
    rows: before.rows.length,
    succeeded: succeeded.length,
    rejected: rejected.length,
    errors: {
      disabled: count("AI_UNAVAILABLE"),
      scope: count("AI_DATA_SCOPE_VIOLATION"),
      role: roleDenied,
      budget: count("RESOURCE_LIMIT_EXCEEDED"),
    },
    successShape: {
      reservedMicros: succeeded[0]?.RESERVED_MICROS,
      estimatedMicros: succeeded[0]?.ESTIMATED_MICROS,
      inputTokens: succeeded[0]?.INPUT_TOKENS,
      outputTokens: succeeded[0]?.OUTPUT_TOKENS,
    },
    output: first,
    modelVisible: true,
    hiddenForReader: hidden.rows.length === 0,
    visibleForMonitor: monitored.rows.length === before.rows.length,
    historyClean: true,
  };
}

async function runAfterRestart(account: AccountService, token: string): Promise<Record<string, unknown>> {
  const forbidden = [PROMPT, REPLY, PRIVATE_ERROR, token];
  const admin = openAdmin(account);
  await sql(account, admin, "USE SECONDARY ROLES NONE");
  const show = await sql(account, admin, "SHOW AI MODELS");
  const showText = JSON.stringify(show);
  check(showText.includes(MODEL), "model did not replay after restart");
  check(!showText.includes(token), "SHOW AI MODELS leaked token after restart");
  const describe = await sql(account, admin, `DESCRIBE AI MODEL ${MODEL}`);
  checkDescribe(describe, token);

  const before = await history(account, admin);
  const beforeSucceeded = before.rows.filter((row) => row.STATE === "SUCCEEDED").length;
  const beforeRejected = before.rows.filter((row) => row.STATE === "REJECTED").length;
  check(before.rows.length === 11, `persisted history rows: ${before.rows.length}`);
  check(beforeSucceeded === 5 && beforeRejected === 6, "persisted history state counts");
  checkHistoryClean(before.rows, forbidden);

  const reply = await invoke(account, admin, Date.now() + 20_000);
  check(reply === REPLY, "invocation after restart failed");
  const after = await history(account, admin);
  const afterSucceeded = after.rows.filter((row) => row.STATE === "SUCCEEDED").length;
  const afterRejected = after.rows.filter((row) => row.STATE === "REJECTED").length;
  check(after.rows.length === 12, `post-restart history rows: ${after.rows.length}`);
  check(afterSucceeded === 6 && afterRejected === 6, "post-restart history state counts");
  for (const row of after.rows.filter((candidate) => candidate.STATE === "SUCCEEDED")) {
    checkSuccessRow(row);
  }
  checkHistoryClean(after.rows, forbidden);

  await expectRejected(
    invoke(account, admin, Date.now() + 20_000, QUERY_ID),
    ["RESOURCE_LIMIT_EXCEEDED"],
    "429-retry-budget",
    forbidden,
  );
  const final = await history(account, admin);
  const finalSucceededRows = final.rows.filter((row) => row.STATE === "SUCCEEDED");
  const finalFailedRows = final.rows.filter((row) => row.STATE === "FAILED");
  const finalRejectedRows = final.rows.filter((row) => row.STATE === "REJECTED");
  check(final.rows.length === 14, `post-retry history rows: ${final.rows.length}`);
  check(finalSucceededRows.length === 6, `post-retry succeeded rows: ${finalSucceededRows.length}`);
  check(finalFailedRows.length === 1, `post-retry failed rows: ${finalFailedRows.length}`);
  check(finalRejectedRows.length === 7, `post-retry rejected rows: ${finalRejectedRows.length}`);
  check(final.rows.length === finalSucceededRows.length + finalFailedRows.length + finalRejectedRows.length,
    "post-retry history states");
  for (const row of finalSucceededRows) checkSuccessRow(row);
  const failedRow = finalFailedRows[0]!;
  const retryRows = finalRejectedRows.filter((row) => row.REQUEST_ID === failedRow.REQUEST_ID);
  check(retryRows.length === 1, "429 retry did not settle exactly two rows for the request");
  const retryRow = retryRows[0]!;
  check(typeof failedRow.ATTEMPT_ID === "string" && failedRow.ATTEMPT_ID.length > 0, "429 failed attempt id");
  check(typeof retryRow.ATTEMPT_ID === "string" && retryRow.ATTEMPT_ID.length > 0, "429 retry attempt id");
  check(failedRow.ATTEMPT_ID !== retryRow.ATTEMPT_ID, "429 failed and retry attempts reused attempt id");
  check(typeof failedRow.REQUEST_ID === "string" && failedRow.REQUEST_ID.length > 0, "429 request id");
  check(failedRow.QUERY_ID === QUERY_ID && retryRow.QUERY_ID === QUERY_ID, "429 query id");
  check(failedRow.STATE === "FAILED" && failedRow.ERROR_CODE === "AI_UNAVAILABLE", "429 failed row state/error");
  check(failedRow.CALLER === "SQL" && failedRow.PURPOSE === "COMPLETE", "429 failed row caller/purpose");
  check(failedRow.ROUTE === ROUTE && failedRow.PRICING_VERSION === PRICING_VERSION, "429 failed row route/pricing");
  check(failedRow.INPUT_TOKENS === 10 && failedRow.OUTPUT_TOKENS === 5, "429 failed row usage");
  check(failedRow.NEURONS_USED === null, "429 failed row neurons");
  check(failedRow.RESERVED_MICROS === 2 && failedRow.ESTIMATED_MICROS === 1, "429 failed row amounts");
  check(retryRow.STATE === "REJECTED" && retryRow.ERROR_CODE === "RESOURCE_LIMIT_EXCEEDED",
    "429 retry row state/error");
  check(retryRow.CALLER === "SQL" && retryRow.PURPOSE === "COMPLETE", "429 retry row caller/purpose");
  check(retryRow.INPUT_TOKENS === null && retryRow.OUTPUT_TOKENS === null && retryRow.NEURONS_USED === null,
    "429 retry row usage");
  check(retryRow.RESERVED_MICROS === 0 && retryRow.ESTIMATED_MICROS === 0, "429 retry row amounts");
  check(new Set(final.rows.map((row) => row.ATTEMPT_ID)).size === final.rows.length, "history attempt ids not unique");
  checkHistoryClean(final.rows, forbidden);

  await sql(account, admin, `DROP AI MODEL ${MODEL}`);
  const droppedShow = await sql(account, admin, "SHOW AI MODELS");
  check(!JSON.stringify(droppedShow).includes(MODEL), "dropped model still listed in SHOW AI MODELS");

  return {
    phase: "afterRestart",
    columns: final.columns,
    restoredModel: true,
    droppedModel: true,
    beforeRows: before.rows.length,
    beforeSucceeded,
    beforeRejected,
    afterRows: after.rows.length,
    afterSucceeded,
    afterRejected,
    finalRows: final.rows.length,
    finalSucceeded: finalSucceededRows.length,
    finalFailed: finalFailedRows.length,
    finalRejected: finalRejectedRows.length,
    output: reply,
    historyClean: true,
  };
}

export async function runAiContract(
  account: AccountService,
  action: AiContractAction,
  token: string,
): Promise<Record<string, unknown>> {
  check(token.startsWith("local-ai-contract-") && token.length >= 32, "synthetic local AI_API_TOKEN is required");
  if (action === "afterRestart") return runAfterRestart(account, token);
  check(action === "run", "invalid AI contract action");
  return runMain(account, token);
}
