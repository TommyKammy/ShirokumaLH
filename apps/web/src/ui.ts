// 動的な値はテキストノードとして扱う。イベント属性や HTML に埋め込まない。
export type Child = Node | string | number | null | undefined | false;
export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  cls = "",
  ...children: Child[]
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  for (const item of children)
    if (item != null && item !== false) node.append(typeof item === "number" ? String(item) : item);
  return node;
}

export function button(label: string, action: () => unknown, cls = "btn"): HTMLButtonElement {
  const node = el("button", cls, label);
  node.type = "button";
  node.addEventListener("click", () => {
    void action();
  });
  return node;
}

export function input(placeholder = "", value = ""): HTMLInputElement {
  const node = el("input", "inp");
  node.placeholder = placeholder;
  node.value = value;
  return node;
}

export function select(values: readonly string[], selected?: string): HTMLSelectElement {
  const node = el("select", "inp");
  for (const val of values) node.add(new Option(val, val));
  if (selected !== undefined) node.value = selected;
  return node;
}

export function field(label: string, control: HTMLElement): HTMLLabelElement {
  return el("label", "field", el("span", "", label), control);
}

export function grid(label: string, columns: string[], rows: Child[][]): HTMLDivElement {
  const head = el("tr");
  for (const column of columns) {
    const th = el("th", "", column);
    th.scope = "col";
    head.append(th);
  }
  const body = el("tbody");
  for (const row of rows) {
    const tr = el("tr");
    for (const cell of row) tr.append(el("td", "", cell ?? el("span", "muted", "NULL")));
    body.append(tr);
  }
  const table = el("table", "tbl", el("thead", "", head), body);
  table.setAttribute("aria-label", label);
  const region = el("div", "scroll", table, !rows.length && el("p", "empty", "該当するデータはありません。"));
  region.tabIndex = 0;
  region.setAttribute("role", "region");
  region.setAttribute("aria-label", label);
  return region;
}
