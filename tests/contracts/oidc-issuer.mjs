#!/usr/bin/env node
// 契約テストのための、手元の試験用のOIDCの発行者（段階1Aの1A-01）。Nodeの標準の機能だけで動く。
//
//   node tests/contracts/oidc-issuer.mjs --port 18090 --client-id contracts --client-secret <秘密>
//
// - 発行者（iss）は `http://localhost:<port>`。ディスカバリ・認可・トークン・JWKS・userinfo を持つ。
// - 認可の入口は、利用者の画面を出さずに `login_hint` の主体（sub）で即座に許可する（`login_hint` がなければ400）。
//   表示名は `User <sub>`。試験用なので、ほかの利用者の確認はしない。
// - PKCE（S256）は必須。nonce はIDトークンに入れて返す。IDトークンは起動ごとに作るRSAの鍵（RS256）で署名する。
// - 本番では使わない（ローカルのポートだけで聞く）。
import { createHash, createSign, generateKeyPairSync, randomBytes, timingSafeEqual } from "node:crypto";
import { createServer } from "node:http";

const args = Object.fromEntries(
  process.argv.slice(2).reduce((acc, a, i, all) => (a.startsWith("--") ? [...acc, [a.slice(2), all[i + 1]]] : acc), []),
);
const port = Number(args.port ?? "18090");
const clientId = args["client-id"] ?? "contracts";
const clientSecret = args["client-secret"] ?? "";
const issuer = `http://localhost:${port}`;

const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
const kid = randomBytes(8).toString("hex");
const jwk = { ...publicKey.export({ format: "jwk" }), kid, alg: "RS256", use: "sig" };

/** 認可コード → 許可の内容（1回だけ使える。60秒で切れる）。 */
const codes = new Map();
/** アクセストークン → 主体。 */
const accessTokens = new Map();

const b64url = (buf) => Buffer.from(buf).toString("base64url");

function signJwt(claims) {
  const header = b64url(JSON.stringify({ alg: "RS256", typ: "JWT", kid }));
  const body = b64url(JSON.stringify(claims));
  const signer = createSign("RSA-SHA256");
  signer.update(`${header}.${body}`);
  return `${header}.${body}.${b64url(signer.sign(privateKey))}`;
}

function sameSecret(a, b) {
  const x = createHash("sha256").update(a).digest();
  const y = createHash("sha256").update(b).digest();
  return timingSafeEqual(x, y);
}

function json(res, status, value) {
  res.writeHead(status, { "content-type": "application/json", "cache-control": "no-store" });
  res.end(JSON.stringify(value));
}

async function form(req) {
  let raw = "";
  for await (const chunk of req) raw += chunk;
  return new URLSearchParams(raw);
}

function clientOf(req, params) {
  const auth = req.headers.authorization ?? "";
  if (auth.startsWith("Basic ")) {
    const [id, secret] = Buffer.from(auth.slice(6), "base64").toString().split(":").map(decodeURIComponent);
    return { id, secret };
  }
  return { id: params.get("client_id"), secret: params.get("client_secret") ?? "" };
}

const server = createServer(async (req, res) => {
  const url = new URL(req.url ?? "/", issuer);
  try {
    if (req.method === "GET" && url.pathname === "/healthz") return json(res, 200, { ok: true });
    if (req.method === "GET" && url.pathname === "/.well-known/openid-configuration") {
      return json(res, 200, {
        issuer,
        authorization_endpoint: `${issuer}/authorize`,
        token_endpoint: `${issuer}/token`,
        userinfo_endpoint: `${issuer}/userinfo`,
        jwks_uri: `${issuer}/jwks`,
        response_types_supported: ["code"],
        subject_types_supported: ["public"],
        id_token_signing_alg_values_supported: ["RS256"],
        code_challenge_methods_supported: ["S256"],
        scopes_supported: ["openid", "profile", "email"],
        token_endpoint_auth_methods_supported: ["client_secret_basic", "client_secret_post"],
      });
    }
    if (req.method === "GET" && url.pathname === "/jwks") return json(res, 200, { keys: [jwk] });
    if (req.method === "GET" && url.pathname === "/authorize") {
      const q = url.searchParams;
      const redirect = q.get("redirect_uri") ?? "";
      if (q.get("client_id") !== clientId) return json(res, 400, { error: "unauthorized_client" });
      if (q.get("response_type") !== "code") return json(res, 400, { error: "unsupported_response_type" });
      if (!/^http:\/\/(localhost|127\.0\.0\.1):\d+\//.test(redirect)) return json(res, 400, { error: "invalid_redirect_uri" });
      if (q.get("code_challenge_method") !== "S256" || !q.get("code_challenge")) {
        return json(res, 400, { error: "invalid_request", error_description: "PKCE (S256) is required" });
      }
      const sub = q.get("login_hint");
      if (!sub) return json(res, 400, { error: "login_required", error_description: "login_hint names the subject" });
      const code = randomBytes(24).toString("base64url");
      codes.set(code, {
        sub,
        name: `User ${sub}`,
        nonce: q.get("nonce"),
        redirect,
        challenge: q.get("code_challenge"),
        scope: q.get("scope") ?? "openid",
        expires: Date.now() + 60_000,
      });
      const to = new URL(redirect);
      to.searchParams.set("code", code);
      if (q.get("state") !== null) to.searchParams.set("state", q.get("state"));
      to.searchParams.set("iss", issuer);
      res.writeHead(302, { location: to.toString() });
      return res.end();
    }
    if (req.method === "POST" && url.pathname === "/token") {
      const p = await form(req);
      const client = clientOf(req, p);
      if (client.id !== clientId || (clientSecret !== "" && !sameSecret(client.secret ?? "", clientSecret))) {
        return json(res, 401, { error: "invalid_client" });
      }
      if (p.get("grant_type") !== "authorization_code") return json(res, 400, { error: "unsupported_grant_type" });
      const grant = codes.get(p.get("code") ?? "");
      codes.delete(p.get("code") ?? "");
      if (grant === undefined || grant.expires < Date.now()) return json(res, 400, { error: "invalid_grant" });
      if (p.get("redirect_uri") !== grant.redirect) return json(res, 400, { error: "invalid_grant" });
      const verifier = p.get("code_verifier") ?? "";
      if (b64url(createHash("sha256").update(verifier).digest()) !== grant.challenge) {
        return json(res, 400, { error: "invalid_grant", error_description: "PKCE verification failed" });
      }
      const now = Math.floor(Date.now() / 1000);
      const accessToken = randomBytes(24).toString("base64url");
      accessTokens.set(accessToken, grant);
      const claims = {
        iss: issuer,
        sub: grant.sub,
        aud: clientId,
        iat: now,
        exp: now + 300,
        name: grant.name,
        email: `${grant.sub}@oidc.example`,
        email_verified: true,
        ...(grant.nonce ? { nonce: grant.nonce } : {}),
      };
      return json(res, 200, {
        access_token: accessToken,
        token_type: "Bearer",
        expires_in: 300,
        scope: grant.scope,
        id_token: signJwt(claims),
      });
    }
    if (req.method === "GET" && url.pathname === "/userinfo") {
      const token = (req.headers.authorization ?? "").replace(/^Bearer\s+/i, "");
      const grant = accessTokens.get(token);
      if (grant === undefined) return json(res, 401, { error: "invalid_token" });
      return json(res, 200, { sub: grant.sub, name: grant.name, email: `${grant.sub}@oidc.example`, email_verified: true });
    }
    json(res, 404, { error: "not_found" });
  } catch (e) {
    json(res, 500, { error: "server_error", error_description: String(e) });
  }
});

server.listen(port, "127.0.0.1", () => console.error(`test OIDC issuer listening on ${issuer}`));
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => server.close(() => process.exit(0)));
