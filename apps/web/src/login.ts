import { button, el, field, input } from "./ui";
import { deviceApproval, verificationPath } from "./device";

export function brand() {
  return el("div", "brand", el("span", "logo", "LH"), "ShirokumaLH");
}

async function post(path: string, body: object) {
  const r = await fetch(path, {
    method: "POST",
    headers: { "content-type": "application/json", "x-shirokuma-client": "WEB" },
    credentials: "same-origin",
    redirect: "error",
    body: JSON.stringify(body),
  });
  const data = await r.json();
  if (!r.ok)
    throw new Error(
      path === "/v1/setup"
        ? "管理者を確定できません。資格情報とユーザー名を確認してください。"
        : data.reason === "REGISTRATION_LIMIT_REACHED"
          ? "登録待ちの上限に達しました。管理者に連絡してください。"
          : path === "/v1/sessions"
            ? "セッションを開けません。管理者に連絡してください。"
            : "ログインできません。認証の設定と入力内容を確認してください。",
    );
  return data;
}

// 同じオリジンに開いた別タブからも、メモリ上のトークンや表示済みの結果を破棄する。
const device = new URLSearchParams(location.search).get("device") === "1";
const callbackURL = device ? verificationPath : "/";
const logout = new BroadcastChannel("shirokuma.logout");
logout.onmessage = () => location.replace(callbackURL);
window.addEventListener("pageshow", (e) => {
  if (e.persisted) location.replace(callbackURL);
});
export async function signOut() {
  // サーバーからの応答を受け取るまでログアウト成功とは扱わない。
  const r = await fetch("/api/auth/sign-out", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: "{}",
  });
  if (!r.ok) throw new Error("ログアウトに失敗しました。再度お試しください。");
  logout.postMessage("logout");
  location.replace(callbackURL);
}

export function login(root: HTMLElement, ready: (token: string, userId: string) => Promise<void>, message = "") {
  const error = el("p", "message");
  error.setAttribute("role", "alert");
  const status = el("p", "muted", message);
  status.setAttribute("role", "status");
  const main = el("main", "login");
  const heading = device ? "CLIログイン" : "ログイン";
  document.title = heading + " — ShirokumaLH";
  const panel = el("section", "login-panel", brand(), el("h1", "", heading), status, error);
  main.append(panel);
  root.replaceChildren(main);
  let busy = false;
  async function run(job: () => Promise<void>) {
    if (busy) return;
    busy = true;
    error.textContent = "";
    try {
      await job();
    } catch (e) {
      error.textContent = e instanceof Error ? e.message : "接続に失敗しました。";
    } finally {
      busy = false;
    }
  }
  const email = input("name@example.com");
  email.type = "email";
  email.autocomplete = "username";
  const password = input();
  password.type = "password";
  password.autocomplete = "current-password";
  const form = el(
    "form",
    "stack",
    field("メールアドレス", email),
    field("パスワード", password),
    el("button", "btn", "ログイン"),
  );
  email.required = password.required = true;
  form.onsubmit = (e) => {
    e.preventDefault();
    void run(async () => {
      try {
        await post("/api/auth/sign-in/email", { email: email.value, password: password.value });
      } finally {
        password.value = "";
      }
      await open();
    });
  };
  const options = el(
    "div",
    "stack",
    button(
      "IDプロバイダでログイン",
      () =>
        run(async () => {
          const data = await post("/api/auth/sign-in/social", { provider: "oidc", callbackURL });
          const url = new URL(data.url);
          if (url.protocol !== "https:" && !(url.protocol === "http:" && ["localhost", "127.0.0.1"].includes(url.hostname)))
            throw new Error("認証先を確認してください。");
          location.assign(url);
        }),
      "btn pri",
    ),
    el("details", "", el("summary", "", "メールアドレスでログイン"), form),
    el("p", "hint", "初めてログインする場合は、管理者による登録が必要です。"),
  );
  if (!device) {
    const link = el("a", "btn", "CLIのコードを確認");
    link.href = verificationPath;
    options.append(link);
  }
  const admin = input("ユーザー名");
  admin.required = true;
  const key = input();
  key.type = "password";
  key.autocomplete = "off";
  key.required = true;
  const setup = el(
    "form",
    "stack",
    field("管理者のユーザー名", admin),
    field("セットアップ用の資格情報", key),
    el("button", "btn pri", "管理者を確定"),
  );
  setup.onsubmit = (e) => {
    e.preventDefault();
    void run(async () => {
      try {
        await post("/v1/setup", { name: admin.value, token: key.value });
      } finally {
        key.value = "";
      }
      await open();
    });
  };
  const owner = el(
    "section",
    "login-panel",
    el("span", "badge b-amber", "デプロイの所有者向け"),
    el("h2", "", "最初の管理者のセットアップ"),
    el("p", "muted", "IDプロバイダでログインした後に、発行済みの資格情報で管理者を確定します。"),
    setup,
  );
  const again = el(
    "div",
    "stack",
    button("登録状況を確認", () => run(open), "btn pri"),
    button("ログアウト", () => run(signOut)),
  );
  async function open() {
    options.remove();
    panel.append(again);
    status.textContent = "セッションを確認しています…";
    const data = await post("/v1/sessions", {}).catch((e) => {
      status.textContent = "";
      main.append(owner);
      throw e;
    });
    if (data.registration) {
      status.textContent = "登録待ちです。管理者の承認後に登録状況を確認してください。";
      main.append(owner);
      return;
    }
    if (!data.token || !data.session?.user_id) throw new Error("セッションを確認できません。");
    if (device) {
      owner.remove();
      if (!data.session.user) throw new Error("ログイン中のユーザー名を確認できません。");
      panel.replaceChildren(brand());
      deviceApproval(panel, data.session, data.token, signOut);
      return;
    }
    await ready(data.token, data.session.user_id);
  }
  panel.append(options);
  if (!message) {
    // ログイン済みかどうかを調べている間に、認証開始のクリックを取りこぼさない。
    options.inert = true;
    void run(async () => {
      const res = await fetch("/api/auth/get-session", { cache: "no-store", redirect: "error" });
      if (res.ok && (await res.json())?.user) await open();
      else status.textContent = device
        ? "ログイン後、手元の端末に表示されたコードを入力してください。"
        : "このデプロイに設定されたIDプロバイダでログインします。";
    }).finally(() => {
      options.inert = false;
    });
  }
}
