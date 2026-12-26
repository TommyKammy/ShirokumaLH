// ログインと同意の画面（段階0の最小のもの。正式な画面は apps/web で作る）。
// どちらも、OAuthの認可の要求に付いた署名付きの問い合わせ（`oauth_query`）をそのまま送り返し、Better Authが
// 元の認可の要求を再開する。外部のスクリプトは読み込まない。
//
// 画面はOIDCのIdPが設定されている構成と、メールとパスワードの構成で切り替える。どちらも埋め込みを拒み、
// 応答をキャッシュさせないヘッダー（`pageHeaders`）と、その画面のインラインのスタイル・スクリプトだけを
// 許すCSPを付ける。
import type { ConsentDetails } from "./auth";

export interface LoginPageOptions {
  /** 汎用のOIDCのIdPでログインする。 */
  oidc: boolean;
  /** メールとパスワードでログインする。 */
  emailPassword: boolean;
  /** その応答だけのCSPのnonce。 */
  nonce: string;
  /** 認証の画面から戻されたエラー（`error`・`error_description`）。 */
  error?: string | undefined;
}

const STYLE = `body{font:16px system-ui,sans-serif;max-width:28rem;margin:3rem auto;padding:0 1rem}
label{display:block;margin:.75rem 0 .25rem}input{width:100%;padding:.5rem;box-sizing:border-box}
button{margin-top:1rem;margin-right:.5rem;padding:.5rem 1rem}#error{color:#b00020;min-height:1.5em}
.hint{color:#555}`;

const CONSENT_STYLE = `:root{font:13px/1.55 Inter,"Noto Sans JP",-apple-system,BlinkMacSystemFont,"Hiragino Sans","Segoe UI",system-ui,sans-serif;color:#171717;background:#f5f5f5;--bg:#f5f5f5;--accent:#fc4b23;--accent-d:#e33f18;--mono:"JetBrains Mono",ui-monospace,SFMono-Regular,Menlo,monospace}
*{box-sizing:border-box}
body,h1,h2,h3,p,dl,dd,dt,ul,ol,li{margin:0}
body{background:var(--bg);-webkit-font-smoothing:antialiased;text-rendering:optimizeLegibility;padding:24px 16px}
button{font:inherit;color:inherit;cursor:pointer}
:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
h2,h3,strong{font-weight:600}
.hint{color:#7b7b78;font-size:12px}
.mono{font:12px/1.65 var(--mono);overflow-wrap:anywhere}
.consent-wrap{max-width:800px;margin:4px auto 8px;padding:0}
.consent-card{padding:26px 28px;border:1px solid #e8e8e8;border-radius:20px;background:#fff;box-shadow:0 1px 2px rgba(17,17,17,.03)}
.consent-head{display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;margin-bottom:12px}
.consent-card h2{font-size:22px;line-height:1.3;font-weight:700;letter-spacing:-.02em;margin-bottom:6px}
.consent-card .hint{font-size:12px}
.badge{display:inline-flex;align-items:center;gap:4px;padding:2.5px 8px;border-radius:999px;background:#f2f2f0;color:#4a4a47;font-size:10.5px;font-weight:600;line-height:1.45;white-space:nowrap}
.b-blue{background:#edf1ff;color:#0044cc}
.b-green{background:#e7f6ee;color:#107a4b}
.b-amber{background:#fff3e0;color:#a15c07}
.kv{display:grid;grid-template-columns:auto minmax(0,1fr);gap:8px 12px;margin:12px 0;font-size:12px}
.kv dt{color:#8a8a87;white-space:nowrap}
.kv dd{min-width:0;overflow-wrap:anywhere}
.kv .mono{font-size:11.5px}
.consent-section{margin-top:12px;font-size:13.5px;font-weight:650}
.scopes{list-style:none;margin:8px 0 0;padding:0}
.scopes li{display:flex;gap:10px;flex-wrap:wrap;align-items:baseline;padding:9px 0;border-top:1px solid #efefed;font-size:12.5px}
.scopes li .mono{font-size:12px}
.consent-note{margin-top:10px}
.actions{display:flex;align-items:center;gap:8px;flex-wrap:wrap}
.consent-actions{margin-top:14px}
.btn{display:inline-flex;align-items:center;justify-content:center;gap:7px;min-height:36px;padding:7px 14px;border:1px solid #dedede;border-radius:10px;background:#fff;font-weight:600;font-size:12.5px;text-align:center;transition:background .15s,border-color .15s,box-shadow .15s,transform .05s}
.btn:hover:not(:disabled){background:#f7f7f6;border-color:#d3d3d1}
.btn:active:not(:disabled){transform:translateY(1px)}
.btn.pri:not(:disabled){background:var(--accent);border-color:var(--accent);color:#fff;box-shadow:0 8px 16px -10px rgba(252,75,35,.65)}
.btn.pri:hover:not(:disabled){background:var(--accent-d);border-color:var(--accent-d)}
.btn.danger:not(:disabled){color:#b42318;border-color:#f1c9c4;background:#fff}
.btn.danger:hover:not(:disabled){background:#fff5f4}
.btn:disabled{opacity:.6;cursor:not-allowed}
.error{color:#b42318;min-height:1.5em;margin-top:10px;font-size:12px}
@media(max-width:560px){
  body{padding:12px}
  .consent-wrap{margin:0}
  .consent-card{padding:18px 15px;border-radius:16px}
  .consent-card h2{font-size:19px}
}`;

const SCOPE_LABELS: Record<string, string> = {
  "sql:read": "読み取り（費用発生の可能性あり）",
  "sql:write": "書き込み",
  "sql:admin": "管理操作",
  "sql:egress": "外部送信",
  "openid": "ログイン中の本人確認（OpenID）",
  "profile": "基本プロフィール",
  "email": "メールアドレス",
  "offline_access": "接続の更新（リフレッシュトークン）",
};

const SCRIPT_HELPERS = `
function signedQueryFrom(search) {
  const raw = search.startsWith("?") ? search.slice(1) : search;
  const params = new URLSearchParams(raw);
  if (!params.has("sig")) return raw;
  const names = new Set(params.getAll("ba_param"));
  if (names.size === 0) return raw;
  const signed = new URLSearchParams();
  for (const [key, value] of params) {
    if (key === "sig" || key === "ba_param" || names.has(key)) signed.append(key, value);
  }
  return signed.toString();
}
const oauthQuery = signedQueryFrom(location.search);
function pageError() {
  const params = new URLSearchParams(location.search);
  const code = params.get("error");
  if (code === "access_denied") return "ログインがキャンセルされました。もう一度お試しください。";
  return params.get("error_description") || code || "";
}
async function post(path, body) {
  const res = await fetch(path, { method: "POST", headers: { "content-type": "application/json" }, credentials: "include", body: JSON.stringify(body) });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.message || data.error_description || data.error || ("HTTP " + res.status));
  return data;
}
function go(data) {
  const target = data && (data.url || data.redirect_uri);
  if (!target) return;
  const url = new URL(target, location.href);
  if (url.protocol !== "https:" && url.protocol !== "http:") throw new Error("不正な移動先です。");
  location.assign(url.toString());
}
function fail(e) { document.getElementById("error").textContent = e.message; }
`;

const CANCEL_SCRIPT = `
const cancel = document.getElementById("cancel");
if (cancel) {
  cancel.hidden = oauthQuery === "";
  cancel.addEventListener("click", () => {
    if (oauthQuery) location.assign("/login/cancel?" + oauthQuery);
  });
}
`;

function escapeHtml(value: string): string {
  return value.replace(/[&<>"']/g, (character) => {
    switch (character) {
      case "&": return "&amp;";
      case "<": return "&lt;";
      case ">": return "&gt;";
      case "\"": return "&quot;";
      default: return "&#39;";
    }
  });
}

function errorText(error: string | undefined): string {
  if (!error) return "";
  return error === "access_denied" ? "ログインがキャンセルされました。もう一度お試しください。" : error;
}

/** ログインと同意の画面に付けるヘッダー（埋め込み禁止・キャッシュ禁止・nonce付きCSP）。 */
export function pageHeaders(nonce: string): Record<string, string> {
  return {
    "cache-control": "no-store",
    "pragma": "no-cache",
    "x-content-type-options": "nosniff",
    "x-frame-options": "DENY",
    "referrer-policy": "no-referrer",
    "content-security-policy":
      `default-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; ` +
      `script-src 'nonce-${nonce}'; style-src 'nonce-${nonce}'; connect-src 'self'`,
  };
}

/** ログインの画面。OIDCの構成ではIDプロバイダ、メールの構成ではメールとパスワードを出す。 */
export function renderLoginPage(options: LoginPageOptions): string {
  const head = `<!doctype html><html lang="ja"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>ShirokumaLH ログイン</title>
<style nonce="${options.nonce}">${STYLE}</style></head>`;
  const cancel = `<button type="button" id="cancel">キャンセル</button>`;
  const error = `<p id="error" role="alert">${escapeHtml(errorText(options.error))}</p>`;
  if (options.oidc) {
    return `${head}
<body><h1>ShirokumaLH</h1><p class="hint">設定されたIDプロバイダ（OIDC）でログインします。</p>
<button type="button" id="oidc">IDプロバイダでログイン</button>${cancel}${error}
<script nonce="${options.nonce}">${SCRIPT_HELPERS}
const initialError = pageError();
if (initialError) document.getElementById("error").textContent = initialError;
document.getElementById("oidc").addEventListener("click", async () => {
  try {
    go(await post("/api/auth/sign-in/social", {
      provider: "oidc",
      callbackURL: "/",
      errorCallbackURL: "/login" + (oauthQuery ? "?" + oauthQuery : ""),
      oauth_query: oauthQuery || undefined,
    }));
  } catch (e) { fail(e); }
});
${CANCEL_SCRIPT}
</script></body></html>`;
  }
  return `${head}
<body><h1>ShirokumaLH</h1><form id="f">
<label for="email">メールアドレス</label><input id="email" type="email" autocomplete="username" required>
<label for="password">パスワード</label><input id="password" type="password" autocomplete="current-password" required>
<button type="submit">ログイン</button>${cancel}${error}</form>
<script nonce="${options.nonce}">${SCRIPT_HELPERS}
const initialError = pageError();
if (initialError) document.getElementById("error").textContent = initialError;
const emailInput = document.getElementById("email");
const passwordInput = document.getElementById("password");
document.getElementById("f").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  try {
    go(await post("/api/auth/sign-in/email", { email: emailInput.value, password: passwordInput.value, oauth_query: oauthQuery || undefined }));
  } catch (e) { fail(e); }
});
${CANCEL_SCRIPT}
</script></body></html>`;
}

function identityText(identity: ConsentDetails["identity"]): string {
  if (identity.method === "email") return escapeHtml(identity.email ?? "");
  return `issuer: ${escapeHtml(identity.issuer ?? "")} ／ subject: ${escapeHtml(identity.subject ?? "")}`;
}

/** 同意の画面。登録と要求を照合した結果だけを表示し、追加のURLパラメータは使わない。 */
export function renderConsentPage(details: ConsentDetails | null, nonce: string): string {
  if (details === null) {
    return `<!doctype html><html lang="ja"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>ShirokumaLH MCP 同意</title>
<style nonce="${nonce}">${CONSENT_STYLE}</style></head>
<body><main class="consent-wrap"><section class="consent-card" aria-labelledby="consent-title">
<div class="consent-head"><span class="badge b-blue">MCP 同意</span></div>
<h2 id="consent-title">認可の要求がありません</h2>
<p class="hint">アプリケーションの接続は、ログインと認可の要求から開始してください。</p>
</section></main></body></html>`;
  }
  const authLabel = details.identity.method === "email" ? "メール" : "OIDC";
  const appName = details.appName === null
    ? '<span class="hint">登録名なし</span>'
    : `<strong>${escapeHtml(details.appName)}</strong> <span class="badge b-green">登録と一致</span>`;
  const connection = details.requestedResources.length > 0
    ? `<dt>接続先</dt><dd class="mono">${details.requestedResources.map(escapeHtml).join("<br>")} <span class="badge b-green">登録と一致</span></dd>`
    : `<dt>接続先</dt><dd><strong>未指定</strong> <span class="badge b-amber">resource 未指定</span></dd>
<dt>既定のaudience</dt><dd class="mono">${details.defaultAudience === null ? "なし" : `${escapeHtml(details.defaultAudience)} <span class="badge b-green">登録と一致</span>`}</dd>
<dt>登録済み候補</dt><dd class="mono">${details.candidateResources.length === 0 ? "なし" : `${details.candidateResources.map(escapeHtml).join("<br>")} <span class="hint">（未要求）</span>`}</dd>`;
  const scopes = details.scopes.map((scope) => {
    const label = Object.hasOwn(SCOPE_LABELS, scope) ? SCOPE_LABELS[scope] : undefined;
    return `<li><span class="mono">${escapeHtml(scope)}</span>${label === undefined ? "" : `<span>${escapeHtml(label)}</span>`}</li>`;
  }).join("");
  return `<!doctype html><html lang="ja"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>ShirokumaLH MCP 同意</title>
<style nonce="${nonce}">${CONSENT_STYLE}</style></head>
<body><main class="consent-wrap"><section class="consent-card" aria-labelledby="consent-title">
<div class="consent-head"><span class="badge b-blue">MCP 同意</span></div>
<h2 id="consent-title">アプリケーションの接続を許可しますか？</h2>
<p class="hint">登録内容と実際の接続先を照合してから選択してください。</p>
<dl class="kv">
<dt>アプリ名</dt><dd>${appName}</dd>
${connection}
<dt>クライアント ID</dt><dd class="mono">${escapeHtml(details.clientId)} <span class="badge b-green">登録と一致</span></dd>
<dt>認証（${authLabel}）</dt><dd>${identityText(details.identity)} <span class="badge b-green">認証済み</span></dd>
</dl>
<p class="hint consent-note">アプリ名はクライアントの自己登録名であり、公式な認定ではありません。</p>
<h3 class="consent-section">要求範囲</h3>
<ul class="scopes">${scopes || '<li><span class="hint">要求された範囲はありません</span></li>'}</ul>
<p class="hint consent-note">許可すると上記の範囲がこのクライアントに付与されます。拒否・中止の場合は何も付与されません。</p>
<div class="actions consent-actions"><button class="btn pri" type="button" id="allow">許可</button><button class="btn danger" type="button" id="deny">拒否</button><button class="btn" type="button" id="cancel">中止</button></div>
<p id="error" class="error" role="alert"></p>
<script nonce="${nonce}">${SCRIPT_HELPERS}
const requestedScopes = (new URLSearchParams(oauthQuery).get("scope") || "").split(" ").filter(Boolean);
const allow = document.getElementById("allow");
const deny = document.getElementById("deny");
const cancel = document.getElementById("cancel");
let busy = false;
function setBusy(value) {
  busy = value;
  allow.disabled = value;
  deny.disabled = value;
  cancel.disabled = value;
}
async function answer(accept) {
  if (busy) return;
  setBusy(true);
  try {
    const body = { accept, oauth_query: oauthQuery };
    if (accept && requestedScopes.length) body.scope = requestedScopes.join(" ");
    go(await post("/api/auth/oauth2/consent", body));
  } catch (e) { setBusy(false); fail(e); }
}
allow.addEventListener("click", () => answer(true));
deny.addEventListener("click", () => answer(false));
cancel.addEventListener("click", () => {
  if (busy) return;
  if (!oauthQuery) { fail(new Error("認可の要求がありません。")); return; }
  setBusy(true);
  location.assign("/login/cancel?" + oauthQuery);
});
</script>
</section></main></body></html>`;
}

/** 認可の要求が無効なときの簡単な画面。 */
export function renderErrorPage(message: string, nonce: string): string {
  return `<!doctype html><html lang="ja"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>ShirokumaLH</title>
<style nonce="${nonce}">${STYLE}</style></head>
<body><h1>ShirokumaLH</h1><p id="error" role="alert">${escapeHtml(message)}</p></body></html>`;
}
