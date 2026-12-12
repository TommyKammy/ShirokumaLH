// 計画08のテストのOAuth 2.1クライアント。MCPのクライアントがすることを、HTTPの要求で順に行う:
// 動的登録 → ログイン → 認可（PKCE S256、resource） → 同意 → トークン（Bearer か DPoP） → リフレッシュ。
// DPoPの証明は jose で作る（ES256。要求ごとに新しい jti）。
import { Client, StreamableHTTPClientTransport } from "@modelcontextprotocol/client";
import { SignJWT, exportJWK, generateKeyPair } from "jose";
import { BASE_URL } from "./base-url";

export type Fetch = (request: Request) => Promise<Response> | Response;

const enc = new TextEncoder();

function b64url(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes)).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}

async function sha256(text: string): Promise<string> {
  return b64url(new Uint8Array(await crypto.subtle.digest("SHA-256", enc.encode(text))));
}

function randomString(): string {
  const b = new Uint8Array(32);
  crypto.getRandomValues(b);
  return b64url(b);
}

/** DPoPの鍵と、証明を作る関数。 */
export async function dpopKey() {
  const { publicKey, privateKey } = await generateKeyPair("ES256", { extractable: true });
  const jwk = await exportJWK(publicKey);
  return {
    async proof(method: string, url: string, accessToken?: string): Promise<string> {
      const payload: Record<string, unknown> = { htm: method, htu: url.split("?")[0], jti: randomString() };
      if (accessToken !== undefined) payload.ath = await sha256(accessToken);
      return new SignJWT(payload)
        .setProtectedHeader({ alg: "ES256", typ: "dpop+jwt", jwk })
        .setIssuedAt()
        .sign(privateKey);
    },
  };
}
export type DpopKey = Awaited<ReturnType<typeof dpopKey>>;

/** ログインして、セッションのクッキーを返す。 */
export async function signIn(fetch: Fetch, email: string, password: string): Promise<string> {
  const res = await fetch(
    new Request(`${BASE_URL}/api/auth/sign-in/email`, {
      method: "POST",
      headers: { "content-type": "application/json", origin: BASE_URL },
      body: JSON.stringify({ email, password }),
    }),
  );
  if (!res.ok) throw new Error(`sign in: ${res.status} ${await res.text()}`);
  const cookies = res.headers.getSetCookie().map((c) => c.split(";")[0]);
  return cookies.join("; ");
}

export interface Tokens {
  access_token: string;
  token_type: string;
  refresh_token?: string;
  scope?: string;
  expires_in?: number;
}

export class OAuthClient {
  clientId = "";
  readonly redirectUri = "http://127.0.0.1:9999/callback";

  constructor(
    private readonly fetch: Fetch,
    /** トークンに求めるaudience（RFC 8707のresource）。 */
    readonly resource: string,
    readonly dpop?: DpopKey,
  ) {}

  private url(path: string): string {
    return `${BASE_URL}/api/auth${path}`;
  }

  async register(name = "test-client"): Promise<void> {
    const res = await this.fetch(
      new Request(this.url("/oauth2/register"), {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          client_name: name,
          redirect_uris: [this.redirectUri],
          token_endpoint_auth_method: "none",
          grant_types: ["authorization_code", "refresh_token"],
          response_types: ["code"],
        }),
      }),
    );
    if (!res.ok) throw new Error(`register: ${res.status} ${await res.text()}`);
    this.clientId = ((await res.json()) as { client_id: string }).client_id;
  }

  /** 認可コードを得る（ログイン済みのクッキーで認可し、同意の画面で許可する）。 */
  async authorize(cookie: string, scope: string): Promise<{ code: string; verifier: string }> {
    const verifier = randomString();
    const challenge = await sha256(verifier);
    const q = new URLSearchParams({
      response_type: "code",
      client_id: this.clientId,
      redirect_uri: this.redirectUri,
      scope,
      state: randomString(),
      code_challenge: challenge,
      code_challenge_method: "S256",
      resource: this.resource,
    });
    let res = await this.fetch(new Request(`${this.url("/oauth2/authorize")}?${q}`, { headers: { cookie }, redirect: "manual" }));
    let location = await locationOf(res);
    if (new URL(location, BASE_URL).pathname === "/consent") {
      const oauthQuery = new URL(location, BASE_URL).search.slice(1);
      res = await this.fetch(
        new Request(this.url("/oauth2/consent"), {
          method: "POST",
          headers: { "content-type": "application/json", cookie, origin: BASE_URL },
          body: JSON.stringify({ accept: true, oauth_query: oauthQuery }),
        }),
      );
      if (!res.ok) throw new Error(`consent: ${res.status} ${await res.text()}`);
      const body = (await res.json()) as { url?: string; redirect_uri?: string };
      location = body.url ?? body.redirect_uri ?? "";
    }
    const code = new URL(location).searchParams.get("code");
    if (code === null) throw new Error(`no code in ${location}`);
    return { code, verifier };
  }

  private async tokenRequest(params: Record<string, string>): Promise<Response> {
    const url = this.url("/oauth2/token");
    const headers: Record<string, string> = { "content-type": "application/x-www-form-urlencoded" };
    if (this.dpop !== undefined) headers.DPoP = await this.dpop.proof("POST", url);
    return this.fetch(
      new Request(url, { method: "POST", headers, body: new URLSearchParams({ client_id: this.clientId, ...params }) }),
    );
  }

  async token(code: string, verifier: string): Promise<Tokens> {
    const res = await this.tokenRequest({
      grant_type: "authorization_code",
      code,
      redirect_uri: this.redirectUri,
      code_verifier: verifier,
      resource: this.resource,
    });
    if (!res.ok) throw new Error(`token: ${res.status} ${await res.text()}`);
    return (await res.json()) as Tokens;
  }

  /** リフレッシュ。応答をそのまま返す（同時のリフレッシュを確かめる）。 */
  refresh(refreshToken: string): Promise<Response> {
    return this.tokenRequest({ grant_type: "refresh_token", refresh_token: refreshToken, resource: this.resource });
  }

  /** 登録からトークンまで。 */
  async login(cookie: string, scope: string): Promise<Tokens> {
    if (this.clientId === "") await this.register();
    const { code, verifier } = await this.authorize(cookie, scope);
    return this.token(code, verifier);
  }
}

async function locationOf(res: Response): Promise<string> {
  const location = res.headers.get("location");
  if (location !== null) return location;
  const body = (await res.json().catch(() => null)) as { url?: string; redirect?: string } | null;
  const url = body?.url ?? body?.redirect;
  if (typeof url !== "string") throw new Error(`no redirect (${res.status})`);
  return url;
}

/** アクセストークンでMCPのクライアントをつなぐ。DPoPの鍵があれば、要求ごとに証明を付ける。 */
export async function mcpClient(fetch: Fetch, tokens: Tokens, dpop?: DpopKey): Promise<Client> {
  const url = `${BASE_URL}/mcp`;
  const transport = new StreamableHTTPClientTransport(new URL(url), {
    fetch: async (input, init) => {
      const request = new Request(input, init);
      if (dpop !== undefined) {
        request.headers.set("authorization", `DPoP ${tokens.access_token}`);
        request.headers.set("DPoP", await dpop.proof(request.method, url, tokens.access_token));
      } else {
        request.headers.set("authorization", `Bearer ${tokens.access_token}`);
      }
      return fetch(request);
    },
  });
  // サーバーはMCP 2026-07-28 だけを受ける（legacy: "reject"）。
  const client = new Client({ name: "shirokuma-test", version: "0.0.0" }, { versionNegotiation: { mode: { pin: "2026-07-28" } } });
  await client.connect(transport);
  return client;
}

/** ツールの結果の本文（JSON）。 */
export function toolJson(result: unknown): { isError: boolean; body: Record<string, unknown> } {
  const r = result as { isError?: boolean; content?: { type: string; text?: string }[] };
  const text = r.content?.find((c) => c.type === "text")?.text ?? "{}";
  return { isError: r.isError === true, body: JSON.parse(text) as Record<string, unknown> };
}
