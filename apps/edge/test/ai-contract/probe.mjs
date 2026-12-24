import assert from "node:assert/strict";

// Drives both local test entries with fixed actions and checks mock counters.
const [phaseArg, key, workersPortArg, nativePortArg, mockWorkersPortArg, mockNativePortArg] =
  process.argv.slice(2);
const action = phaseArg === "run" ? "run" : phaseArg === "restart" ? "afterRestart" : null;
if (!action || !key) {
  console.error("usage: probe.mjs run|restart <key> <workers-port> <native-port> <workers-mock-port> <native-mock-port>");
  process.exit(2);
}
const targets = [
  { name: "workers", port: Number(workersPortArg), mockPort: Number(mockWorkersPortArg) },
  { name: "native", port: Number(nativePortArg), mockPort: Number(mockNativePortArg) },
];
const expectedSends = action === "run" ? 5 : 7;
const expectedRateLimited = action === "run" ? 0 : 1;

async function post(port, body, headerKey) {
  const headers = { "content-type": "application/json" };
  if (headerKey !== undefined) headers["x-contract-key"] = headerKey;
  return fetch(`http://127.0.0.1:${port}/__ai_contract`, {
    method: "POST",
    headers,
    body: JSON.stringify(body),
  });
}

const summaries = [];
for (const target of targets) {
  const denied = await post(target.port, { action }, "wrong-local-key");
  assert.equal(denied.status, 403, `${target.name} accepted a wrong contract key`);
  const missing = await post(target.port, { action });
  assert.equal(missing.status, 403, `${target.name} accepted a missing contract key`);
  if (action === "run") {
    const invalid = await post(target.port, { action: "__invalid_fixture__" }, key);
    assert.equal(invalid.status, 400, `${target.name} accepted an invalid action`);
  }
  const response = await post(target.port, { action }, key);
  const body = await response.text();
  assert.equal(response.status, 200, `${target.name} probe HTTP ${response.status}: ${body}`);
  const summary = JSON.parse(body);

  const statsResponse = await fetch(`http://127.0.0.1:${target.mockPort}/__stats`);
  assert.equal(statsResponse.status, 200, `${target.name} mock stats unavailable`);
  const stats = await statsResponse.json();
  assert.equal(stats.requests, expectedSends, `${target.name} mock request count: ${stats.requests}`);
  assert.equal(stats.valid, expectedSends, `${target.name} mock valid count: ${stats.valid}`);
  assert.equal(stats.unauthorized, 0, `${target.name} mock saw invalid authorization`);
  assert.equal(stats.sawPrompt, true, `${target.name} mock did not receive the fixed synthetic prompt`);
  assert.equal(stats.maxActive, 3, `${target.name} mock concurrent peak: ${stats.maxActive}`);
  assert.equal(stats.rateLimited, expectedRateLimited, `${target.name} mock 429 count: ${stats.rateLimited}`);
  summaries.push(summary);
}

assert.deepEqual(summaries[0], summaries[1], "Workers and native summaries differ");
const summary = summaries[0];
if (action === "run") {
  console.log(
    `OK: AI contracts (run) on both targets: history=${summary.rows}, ` +
      `ok=${summary.succeeded}, rejected=${summary.rejected}, budget<=8 micros`,
  );
} else {
  console.log(
    `OK: AI contracts (restart) on both targets: history=${summary.finalRows}, ` +
      `succeeded=${summary.finalSucceeded}, failed=${summary.finalFailed}, rejected=${summary.finalRejected}, ` +
      `sends=${expectedSends}, rateLimited=${expectedRateLimited}`,
  );
}
