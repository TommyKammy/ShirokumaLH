// ログインと同意の画面（段階0の最小のもの。正式な画面は apps/web で作る）。
// どちらも、OAuthの認可の要求に付いた署名付きの問い合わせ（`oauth_query`）をそのまま送り返し、Better Authが
// 元の認可の要求を再開する。外部のスクリプトは読み込まない。

const STYLE = `body{font:16px system-ui,sans-serif;max-width:28rem;margin:3rem auto;padding:0 1rem}
label{display:block;margin:.75rem 0 .25rem}input{width:100%;padding:.5rem;box-sizing:border-box}
button{margin-top:1rem;padding:.5rem 1rem}#error{color:#b00020;min-height:1.5em}`;

const SCRIPT_HELPERS = `
const oauthQuery = location.search.startsWith("?") ? location.search.slice(1) : "";
async function post(path, body) {
  const res = await fetch(path, { method: "POST", headers: { "content-type": "application/json" }, credentials: "include", body: JSON.stringify(body) });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.message || data.error_description || data.error || ("HTTP " + res.status));
  return data;
}
function go(data) { const url = data.url || data.redirect_uri; if (url) location.assign(url); }
function fail(e) { document.getElementById("error").textContent = e.message; }
`;

export const LOGIN_PAGE = `<!doctype html><html lang="ja"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>ShirokumaLH ログイン</title><style>${STYLE}</style></head>
<body><h1>ShirokumaLH</h1><form id="f">
<label for="email">メールアドレス</label><input id="email" type="email" autocomplete="username" required>
<label for="password">パスワード</label><input id="password" type="password" autocomplete="current-password" required>
<button type="submit">ログイン</button><p id="error" role="alert"></p></form>
<script>${SCRIPT_HELPERS}
document.getElementById("f").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  try {
    go(await post("/api/auth/sign-in/email", { email: email.value, password: password.value, oauth_query: oauthQuery || undefined }));
  } catch (e) { fail(e); }
});
</script></body></html>`;

export const CONSENT_PAGE = `<!doctype html><html lang="ja"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>ShirokumaLH アクセスの許可</title><style>${STYLE}</style></head>
<body><h1>アクセスの許可</h1><p>アプリケーション <strong id="client"></strong> が、次の範囲であなたのShirokumaLHを使うことを求めています。</p>
<ul id="scopes"></ul>
<button id="allow">許可する</button> <button id="deny">許可しない</button><p id="error" role="alert"></p>
<script>${SCRIPT_HELPERS}
const params = new URLSearchParams(oauthQuery);
document.getElementById("client").textContent = params.get("client_id") || "";
for (const s of (params.get("scope") || "").split(" ").filter(Boolean)) {
  const li = document.createElement("li"); li.textContent = s; document.getElementById("scopes").append(li);
}
async function answer(accept) {
  try { go(await post("/api/auth/oauth2/consent", { accept, oauth_query: oauthQuery })); } catch (e) { fail(e); }
}
document.getElementById("allow").addEventListener("click", () => answer(true));
document.getElementById("deny").addEventListener("click", () => answer(false));
</script></body></html>`;
