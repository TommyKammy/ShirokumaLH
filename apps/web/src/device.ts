import { button, el, field, input } from "./ui";

// URL やストレージにコードを置かない。OIDC から戻った後、端末の表示を本人が入力する。
export const verificationPath = "/?device=1";
const scopes = {
  "sql:read": "データの読み取り",
  "sql:write": "データの追加・変更・削除",
  "sql:admin": "オブジェクトや権限の管理",
  "sql:egress": "データの外部送信",
};
type DeviceRequest = { user_code: string; user_id: string; scope: string };
type Account = { user: string; user_id: string };

class InvalidCode extends Error {}
const uncertain = "応答を確認できません。再度操作する前に、CLIでログインの結果を確認してください。";

async function post(path: string, body: object, token: string) {
  const res = await fetch(path, {
    method: "POST",
    mode: "same-origin",
    credentials: "same-origin",
    redirect: "error",
    cache: "no-store",
    headers: { "content-type": "application/json", authorization: "Bearer " + token },
    body: JSON.stringify(body),
  }).catch(() => null);
  if (res?.status === 400) throw new InvalidCode("コードを確認できません。入力内容と有効期限を確認してください。");
  if (res?.status === 401) throw new Error("セッションが切れました。ページを再読み込みしてログインしてください。");
  if (res?.status === 403) throw new Error("このアカウントで手続きできません。ログインし直してください。");
  if (res?.status === 429) throw new Error("しばらく待ってから再度お試しください。");
  if (res?.status !== 200)
    throw new Error(path === "/v1/cli/decision" ? uncertain : "コードを照会できません。再度お試しください。");
  return res.json().catch(() => null);
}

export async function verifyDevice(text: string, user_id: string, token: string): Promise<DeviceRequest> {
  const parts = /^([a-zA-Z0-9]{4})-?([a-zA-Z0-9]{4})$/.exec(text.trim());
  if (!parts) throw new InvalidCode("CLIに表示された英数字8文字を入力してください。");
  const user_code = (parts[1] + "-" + parts[2]).toUpperCase();
  const data = await post("/v1/cli/verify", { user_code, user_id }, token);
  if (
    data?.client_id !== "shirokumalh-cli" ||
    data.user_code !== user_code ||
    typeof data.scope !== "string" ||
    !data.scope.split(" ").every((key: string) => Object.hasOwn(scopes, key))
  )
    throw new Error("CLIと要求された権限を確認できません。CLIでログインをやり直してください。");
  return { user_code, user_id, scope: data.scope };
}

export async function decideDevice(request: DeviceRequest, approve: boolean, token: string): Promise<void> {
  const result = await post("/v1/cli/decision", { ...request, approve }, token);
  if (result?.status !== (approve ? "approved" : "denied")) throw new Error(uncertain);
}

export function deviceApproval(panel: HTMLElement, account: Account, token: string, signOut: () => Promise<void>) {
  const title = el("h1");
  title.tabIndex = -1;
  const error = el("p", "message");
  error.id = "device-error";
  error.setAttribute("role", "alert");
  const content = el("div", "stack");
  const identity = el("p", "device-account", el("bdi", "", account.user), " としてログイン中");
  const logout = button("ログアウト", () => signOut().catch((e) => (error.textContent = e.message)), "link");
  const home = el("a", "", "ワークベンチへ");
  home.href = "/";
  panel.classList.add("device");
  panel.append(title, identity, content, error, el("div", "device-links", home, logout));

  function show(heading: string, ...children: HTMLElement[]) {
    document.title = heading + " — ShirokumaLH";
    title.textContent = heading;
    error.textContent = "";
    content.replaceChildren(...children);
    title.focus();
  }

  function enter() {
    const code = input("XXXX-XXXX");
    code.id = "device-code";
    code.name = "user_code";
    code.required = true;
    code.autocomplete = "one-time-code";
    code.autocapitalize = "none";
    code.setAttribute("autocorrect", "off");
    code.spellcheck = false;
    code.enterKeyHint = "next";
    code.classList.add("device-code");
    const label = field("CLIに表示されたコード", code);
    label.htmlFor = code.id;
    const hint = el("p", "hint", "英数字8文字（必須）。ハイフンは省略できます。");
    hint.id = "device-hint";
    code.setAttribute("aria-describedby", hint.id + " " + error.id);
    const submit = el("button", "btn pri", "コードを確認");
    submit.type = "submit";
    const form = el("form", "stack", label, hint, submit);
    form.method = "post";
    form.action = "/v1/cli/verify";
    code.oninput = () => {
      error.textContent = "";
      code.removeAttribute("aria-invalid");
    };
    form.onsubmit = async (e) => {
      e.preventDefault();
      if (submit.disabled) return;
      code.readOnly = submit.disabled = true;
      error.textContent = "";
      try {
        const request = await verifyDevice(code.value, account.user_id, token);
        review(request);
      } catch (err) {
        error.textContent = (err as Error).message;
        if (err instanceof InvalidCode) code.setAttribute("aria-invalid", "true");
      } finally {
        code.readOnly = submit.disabled = false;
        if (code.isConnected) code.focus();
      }
    };
    show(
      "CLIログイン",
      el("p", "", "自分でログインを開始した端末のコードだけを入力してください。他の人から届いたコードは入力しないでください。"),
      form,
    );
  }

  function review(request: DeviceRequest) {
    const list = el("ul", "device-scopes");
    for (const key of request.scope.split(" ")) {
      list.append(el("li", "", scopes[key as keyof typeof scopes], el("code", "muted", key)));
    }
    const deny = button("拒否する", () => decide(false));
    const approve = button("承認する", () => decide(true), "btn pri");
    const back = button("コードを入力し直す", enter, "link");
    async function decide(allow: boolean) {
      if (approve.disabled) return;
      back.disabled = deny.disabled = approve.disabled = true;
      error.textContent = "";
      try {
        await decideDevice(request, allow, token);
        show(
          allow ? "CLIログインを承認しました" : "CLIログインを拒否しました",
          el("p", "", allow ? "端末に戻ってログイン結果を確認してください。" : "このコードでのログインはできません。"),
        );
      } catch (err) {
        error.textContent = (err as Error).message;
        back.disabled = deny.disabled = approve.disabled = false;
        deny.focus();
      }
    }
    show(
      "CLIログインの確認",
      el("p", "", "手元の端末に表示されたコードと一致することを確認してください。"),
      el("strong", "device-code device-preview", request.user_code),
      el("p", "", "承認すると、ShirokumaLH CLI はこのアカウントの権限の範囲で次の操作ができます。"),
      list,
      el("div", "device-actions", deny, approve),
      back,
    );
  }
  enter();
}
