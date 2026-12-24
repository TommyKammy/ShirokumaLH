import http from "node:http";

// Local-only OpenAI-compatible mock for scripts/ai-contracts.sh. No external
// calls, no request-body logging, fixed synthetic usage, synthetic token only.
const args = process.argv.slice(2);
function arg(name, fallback) {
  const i = args.indexOf(name);
  return i >= 0 && i + 1 < args.length ? args[i + 1] : fallback;
}
const port = Number(arg("--port"));
const token = arg("--token", "");
const holdMs = Number(arg("--hold-ms", "350"));
const model = arg("--model", "contract-complete-v1");
const prompt = "SYNTHETIC_AI_CONTRACT_PROMPT_DO_NOT_LEAK_7f3a";
const reply = "SYNTHETIC_AI_CONTRACT_REPLY_91c2";
const privateError = "SYNTHETIC_AI_CONTRACT_PRIVATE_PROVIDER_ERROR_DO_NOT_LEAK_4d8e";
if (!Number.isInteger(port) || port <= 0 || !token) {
  console.error("mock-openai: --port and --token are required");
  process.exit(2);
}

let requests = 0;
let valid = 0;
let unauthorized = 0;
let active = 0;
let maxActive = 0;
let sawPrompt = false;
let rateLimited = 0;

const server = http.createServer((req, res) => {
  const path = new URL(req.url ?? "/", "http://127.0.0.1").pathname;
  if (req.method === "GET" && path === "/__stats") {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ ready: true, requests, valid, unauthorized, active, maxActive, sawPrompt, rateLimited }));
    return;
  }
  if (req.method !== "POST" || path !== "/v1/chat/completions") {
    res.writeHead(404);
    res.end();
    return;
  }
  if (req.headers.authorization !== `Bearer ${token}`) {
    unauthorized++;
    res.writeHead(401);
    res.end();
    return;
  }
  requests++;
  const isRateLimited = requests === 7;
  if (isRateLimited) rateLimited++;
  let raw = "";
  req.on("data", (chunk) => {
    raw += chunk;
    if (raw.length > 64 * 1024) req.destroy();
  });
  req.on("end", () => {
    let body;
    try {
      body = JSON.parse(raw);
    } catch {
      res.writeHead(400);
      res.end();
      return;
    }
    if (!body || body.model !== model || !Array.isArray(body.messages)) {
      res.writeHead(400);
      res.end();
      return;
    }
    if (raw.includes(prompt)) sawPrompt = true;
    valid++;
    active++;
    if (active > maxActive) maxActive = active;
    setTimeout(() => {
      active--;
      if (isRateLimited) {
        res.writeHead(429, { "content-type": "application/json" });
        res.end(JSON.stringify({
          error: { message: privateError, type: "rate_limit_error" },
          usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
        }));
        return;
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({
        id: "chatcmpl-ai-contract",
        object: "chat.completion",
        created: Math.floor(Date.now() / 1000),
        model,
        choices: [{
          index: 0,
          message: { role: "assistant", content: reply },
          finish_reason: "stop",
        }],
        usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
      }));
    }, holdMs);
  });
});

server.listen(port, "127.0.0.1", () => {
  console.log(`mock-openai listening on http://127.0.0.1:${port}`);
});
function shutdown() {
  server.close(() => process.exit(0));
  setTimeout(() => process.exit(0), 1000).unref();
}
process.on("SIGTERM", shutdown);
process.on("SIGINT", shutdown);
