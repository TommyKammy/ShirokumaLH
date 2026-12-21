import { ApiError, quote } from "./client";
import { deletedButton, tableActions, tableName as fullName } from "./table-history";
import { records, type Target, type View } from "./shared";
import { button, el, field, grid, input, select } from "./ui";

type Column = { name: string; required: boolean };
type Cell = string | boolean | null;
interface Preview {
  columns: string[];
  headers: string[];
  rows: Cell[][];
}
type Row = Record<string, unknown>;
const read = (v: View, sql: string) => v.client.sql(sql, { signal: v.signal });
const changed = "表示していたテーブルと一致しません。テーブルを選び直してください。";

function checkTarget(v: View, objectId: string | undefined) {
  const { operationId } = v.params;
  if (
    !objectId ||
    (v.params.objectId && objectId !== v.params.objectId) ||
    (operationId && v.client.uploadTarget(operationId) !== objectId)
  )
    throw new Error(changed);
}

async function details(v: View, target: Target) {
  const name = fullName(target);
  const [description, access, schema] = await Promise.all([
    read(v, "DESCRIBE TABLE " + name),
    read(v, "SHOW GRANTS ON TABLE " + name),
    read(v, "SHOW GRANTS ON SCHEMA " + target.slice(0, 2).map(quote).join(".")),
  ]);
  v.signal.throwIfAborted();
  const grants = records(access);
  const can = (rows: Row[], privilege: string) =>
    rows.some(
      (g) =>
        v.session.active_roles.includes(String(g.grantee_name)) &&
        (g.privilege === privilege || g.privilege === "OWNERSHIP"),
    );
  const canUpload = can(grants, "INSERT"),
    canCreate = can(records(schema), "CREATE TABLE"),
    canSelect = can(grants, "SELECT");
  return {
    name,
    columns: records(description),
    objectId: description.objectId,
    grants,
    canUpload,
    canCreate,
    canSelect,
  };
}

async function tables(v: View) {
  const all = records(await read(v, "SHOW TABLES IN ACCOUNT"));
  v.signal.throwIfAborted();
  const find = input("テーブル名で検索");
  const list = el("div");
  const display = () => {
    const rows = all.filter((r) => String(r.name).toUpperCase().includes(find.value.toUpperCase()));
    list.replaceChildren(
      grid(
        "テーブル一覧",
        ["テーブル", "データベース", "スキーマ", "所有者", "コメント"],
        rows.map((r) => {
          const target: Target = [String(r.database_name), String(r.schema_name), String(r.name)];
          const open = button(target[2], () => v.go("table", { ...v.params, target }), "link");
          return [open, target[0], target[1], String(r.owner ?? "—"), String(r.comment ?? "")];
        }),
      ),
    );
  };
  find.oninput = display;
  display();
  v.root.append(
    el(
      "section",
      "panel stack",
      el("div", "td-heading-row", el("h2", "", "テーブル"), !v.params.operationId && deletedButton(v)),
      v.params.operationId &&
        el("p", "note info", "取り込みを再開するテーブルを選択してください。元のテーブルの ID と照合します。"),
      field("検索", find),
      list,
    ),
  );
}

function restrictions(c: Row) {
  const policies = el("div", "td-flags");
  for (const [key, title] of [
    ["policy name", "マスキング"],
    ["row access policy", "行アクセス"],
  ] as const) {
    if (c[key]) policies.append(el("span", "badge b-blue", title + "  " + String(c[key])));
  }
  return policies;
}

export async function table(v: View) {
  const { target, operationId } = v.params;
  if (!target) return tables(v);
  const { columns, grants, objectId, canUpload, canSelect, canCreate, name } = await details(v, target);
  if (operationId || v.params.objectId) checkTarget(v, objectId);
  const owner = grants.find((g) => g.privilege === "OWNERSHIP")?.grantee_name;
  const actions = el(
    "div",
    "line",
    button("ワークシートで照会", () => v.go("worksheet", { sql: "SELECT * FROM " + name + " LIMIT 100" })),
  );
  if (objectId && canUpload) {
    actions.append(
      button(
        operationId ? "同じ ID で取り込みを再開" : "ファイルを取り込む",
        () => v.go("upload", { ...v.params, target, objectId }),
        "btn pri",
      ),
    );
  }
  const travel =
    objectId && !operationId
      ? tableActions(v, actions, target, objectId, canSelect, canCreate, v.session.active_roles.includes(String(owner)))
      : null;
  const policies = new Map<string, Set<string>>();
  for (const col of columns) {
    for (const [key, type] of [
      ["policy name", "マスキング"],
      ["row access policy", "行アクセス"],
    ] as const) {
      if (!col[key]) continue;
      const policy = type + "  " + String(col[key]);
      if (!policies.has(policy)) policies.set(policy, new Set());
      policies.get(policy)!.add(String(col.name));
    }
  }
  const attrs = grid(
    "列の定義",
    ["列", "型", "NULL", "ポリシー", "コメント"],
    columns.map((c) => [
      el("span", "mono", String(c.name)),
      el("span", "mono", String(c.type)),
      c["null?"] === "N" ? "NOT NULL" : "可",
      restrictions(c),
      [c["primary key"] === "Y" && "主キー（強制しない）", c["unique key"] === "Y" && "一意キー（強制しない）", c.comment]
        .filter(Boolean)
        .join(" · "),
    ]),
  );
  const rights = grid(
    "テーブルの権限",
    ["権限", "ロール", "付与権", "付与者"],
    grants.map((g) => [
      String(g.privilege),
      String(g.grantee_name),
      g.grant_option ? "あり" : "なし",
      String(g.granted_by ?? "—"),
    ]),
  );
  const body = el("div", "td-main", attrs);
  const switches = el("div", "td-switches");
  switches.setAttribute("role", "group");
  switches.setAttribute("aria-label", "テーブルの情報");
  for (const [label, pane] of [
    ["列", attrs],
    ["権限", rights],
    ["Time Travel", travel],
  ] as const) {
    if (!pane) continue;
    const item = button(
      label,
      () => {
        for (const b of switches.children) b.setAttribute("aria-pressed", String(b === item));
        body.replaceChildren(pane);
      },
      "td-switch",
    );
    item.setAttribute("aria-pressed", String(pane === attrs));
    switches.append(item);
  }
  const summary = el(
    "aside",
    "stack",
    el(
      "section",
      "panel stack",
      el("h3", "", "ポリシー"),
      !policies.size && el("span", "muted", "割り当てはありません。"),
      ...Array.from(policies, ([key, names]) => el("div", "td-pair", key, el("span", "mono muted", [...names].join(", ")))),
    ),
    el(
      "section",
      "panel stack",
      el("h3", "", "権限"),
      ...grants.map((g) =>
        el("div", "td-pair", el("span", "badge", String(g.privilege)), el("span", "mono", String(g.grantee_name))),
      ),
    ),
  );
  v.root.append(
    el(
      "section",
      "panel td-heading",
      el(
        "div",
        "td-heading-row",
        el(
          "div",
          "",
          el(
            "div",
            "line",
            el("h2", "", target[2]),
            el("span", "badge", "テーブル"),
            policies.size > 0 && el("span", "badge b-blue", "ポリシー " + policies.size + "件"),
          ),
          el("p", "muted", target[0] + " / " + target[1] + " · 所有者 " + String(owner ?? "—")),
        ),
        actions,
      ),
      operationId &&
        !canUpload &&
        el("p", "note warn", "このロールでは取り込みを再開できません。INSERT 権限を確認してください。"),
      switches,
    ),
    el("div", "td-split", body, summary),
  );
}

const limit = "1〜1,000 行のデータを選択してください。";
const formatError = "ファイルの形式を確認してください。";
const maxFile = 8 * 1024 * 1024;
const maxBody = 256 * 1024;
const bodyLimit = "送信データが 256 KiB を超えています。行数を減らしてください。";
const utf8 = (ignoreBOM = false) => new TextDecoder("utf-8", { fatal: true, ignoreBOM });
const numberToken = /"(?:[^"\\]|\\.)*"(\s*:)?|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g;

// split や JSON.parse が大量の配列を確保する前に、引用符の外だけを数える。
// CSV の改行は指定する。自動判別で異なる改行を含む行が連結されるのを防ぐ。
function inspectText(text: string, csv: boolean) {
  let quoted = false,
    records = 0,
    separators = 0;
  let newline: "\r" | "\n" | "\r\n" | undefined;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (ch === '"')
      quoted = !quoted; // CSV の "" は2回反転して元に戻る
    else if (quoted) {
      if (!csv && ch === "\\") i++;
    } else if (ch === ",") {
      if (++separators > maxBody) throw new Error(bodyLimit);
    } else if (csv && (ch === "\r" || ch === "\n")) {
      const ending = ch === "\r" && text[i + 1] === "\n" ? "\r\n" : ch;
      if (newline && newline !== ending) throw new Error("CSV の改行コードをそろえてください。");
      newline = ending;
      if (ending === "\r\n") i++;
      if (++records > 1001) throw new Error(limit);
    } else if (!csv && ch === "{" && ++records > 1000) throw new Error(limit);
  }
  return newline ?? "\n";
}

function jsonRows(text: string) {
  // 先に構文を検査。次に文字列の中を除いて数値を原文のまま文字列化し、丸めを避ける。
  let keys = 0;
  let rows: unknown;
  try {
    JSON.parse(text);
    rows = JSON.parse(
      text.replace(numberToken, (token, colon) => {
        if (colon) keys++;
        return token.startsWith('"') ? token : JSON.stringify(token);
      }),
    );
  } catch {
    throw new Error("JSON のオブジェクト配列を指定してください。");
  }
  if (!Array.isArray(rows) || rows.length < 1 || rows.length > 1000) throw new Error(limit);
  if (rows.some((row) => !row || typeof row !== "object" || Array.isArray(row))) throw new Error(formatError);
  const headers = Object.keys(rows[0]);
  if (
    keys !== rows.length * headers.length ||
    rows.some((row) => Object.keys(row).length !== headers.length || headers.some((k) => !Object.hasOwn(row, k)))
  ) {
    throw new Error("各行のキーをそろえ、同じキーを重複させないでください。");
  }
  return { headers, data: rows.map((row) => headers.map((k) => row[k] as unknown)) };
}

// 丸められるミリ秒より小さい桁も整数のまま保持する。
function timestamp(nanos: bigint) {
  const remainder = ((nanos % 1000000000n) + 1000000000n) % 1000000000n;
  const seconds = (nanos - remainder) / 1000000000n;
  return new Date(Number(seconds) * 1000).toISOString().slice(0, 19) + "." + String(remainder).padStart(9, "0") + "Z";
}

// Parquet DECIMAL の物理値は符号付き整数。バイト配列はビッグエンディアンの2の補数。
function decimal(value: unknown, scale: number): string {
  let n: bigint;
  if (value instanceof Uint8Array && value.length > 0 && value.length <= 16) {
    n = value[0]! >= 128 ? -1n : 0n;
    for (const byte of value) n = n * 256n + BigInt(byte);
  } else if (typeof value === "bigint" || (typeof value === "number" && Number.isSafeInteger(value))) {
    n = BigInt(value);
  } else throw new Error(formatError);
  if (!scale) return String(n);
  const digits = String(n < 0n ? -n : n).padStart(scale + 1, "0");
  return (n < 0n ? "-" : "") + digits.slice(0, -scale) + "." + digits.slice(-scale);
}

// ページの展開・配列確保の前に、フッターの集計値と各ページの宣言値を突き合わせる。
async function checkPages(buffer: ArrayBuffer, metadata: import("hyparquet").FileMetaData) {
  const { parquetHeader } = await import("hyparquet/src/column.js");
  let remaining = maxFile;
  for (const group of metadata.row_groups) {
    if (group.columns.length !== metadata.schema.length - 1) throw new Error(formatError);
    for (const [i, column] of group.columns.entries()) {
      const meta = column.meta_data;
      if (
        !meta ||
        column.file_path ||
        meta.num_values !== group.num_rows ||
        meta.path_in_schema[0] !== metadata.schema[i + 1]?.name
      )
        throw new Error(formatError);
      const start = Number(meta.dictionary_page_offset || meta.data_page_offset);
      const size = Number(meta.total_compressed_size);
      const reader = { view: new DataView(buffer, start, size), offset: 0 };
      let values = 0;
      while (reader.offset < size) {
        const page = parquetHeader(reader);
        const v2 = page.data_page_header_v2;
        const dict = page.type === "DICTIONARY_PAGE";
        const header = dict ? page.dictionary_page_header : page.type === "DATA_PAGE" ? page.data_page_header : v2;
        if (
          !header ||
          !(header.num_values >= 0 && header.num_values <= 1000) ||
          !(page.compressed_page_size >= 0 && page.uncompressed_page_size >= 0)
        )
          throw new Error(formatError);
        if (
          v2 &&
          (v2.num_nulls < 0 ||
            v2.num_nulls > v2.num_values ||
            v2.repetition_levels_byte_length < 0 ||
            v2.definition_levels_byte_length < 0)
        )
          throw new Error(formatError);
        // 前の文字列の一部を何度もコピーする方式は、展開後のサイズを事前に制限できない。
        if (header.encoding === "DELTA_BYTE_ARRAY") {
          throw new Error("Parquet の DELTA_BYTE_ARRAY は CSV に変換して取り込んでください。");
        }
        if (!dict) values += header.num_values;
        remaining -= page.uncompressed_page_size;
        if (remaining < 0) throw new Error("展開後の Parquet データが大きすぎます。");
        reader.offset += page.compressed_page_size;
      }
      if (reader.offset !== size || BigInt(values) !== group.num_rows) throw new Error(formatError);
    }
  }
}

async function parquetRows(buffer: ArrayBuffer) {
  const { parquetMetadata, parquetRead } = await import("hyparquet");
  const metadata = parquetMetadata(buffer);
  if (metadata.num_rows < 1n || metadata.num_rows > 1000n) throw new Error(limit);
  if (
    metadata.row_groups.some((g) => g.num_rows < 0n || g.total_byte_size < 0n) ||
    metadata.row_groups.reduce((sum, g) => sum + g.num_rows, 0n) !== metadata.num_rows
  )
    throw new Error(formatError);
  if (metadata.row_groups.reduce((size, group) => size + group.total_byte_size, 0n) > BigInt(maxFile)) {
    throw new Error("展開後の Parquet データが大きすぎます。");
  }
  const fields = metadata.schema.slice(1);
  // セルは最小でも空文字と区切りで3バイト。
  if (BigInt(fields.length * 3) * metadata.num_rows > BigInt(maxBody)) throw new Error(bodyLimit);
  if (
    fields.some(
      (f) =>
        f.num_children ||
        f.repetition_type === "REPEATED" ||
        f.converted_type?.startsWith("TIME_") ||
        f.logical_type?.type === "TIME" ||
        f.converted_type === "JSON" ||
        f.logical_type?.type === "JSON",
    )
  ) {
    throw new Error("Parquet の入れ子、TIME、JSON は CSV の文字列に変換して取り込んでください。");
  }
  await checkPages(buffer, metadata);
  const decimals = new Map<number, number>();
  fields.forEach((field, i) => {
    if (field.logical_type?.type === "DATE") field.converted_type = "DATE";
    if (field.converted_type !== "DECIMAL" && field.logical_type?.type !== "DECIMAL") return;
    const scale = field.logical_type?.type === "DECIMAL" ? field.logical_type.scale : (field.scale ?? 0);
    if (!Number.isInteger(scale) || scale < 0 || scale > 38) throw new Error(formatError);
    decimals.set(i, scale);
    // hyparquet の既定の DECIMAL 変換は Number を経由するため、元の整数として読む。
    delete field.converted_type;
    delete field.logical_type;
  });
  const headers = fields.map((f) => f.name);
  let data: unknown[][] = [];
  const decoder = utf8(true); // ファイル先頭と異なり、セル内の U+FEFF はデータとして扱う
  await parquetRead({
    file: buffer,
    metadata,
    utf8: false,
    rowFormat: "array",
    parsers: {
      timestampFromMilliseconds: (n) => timestamp(n * 1000000n),
      timestampFromMicroseconds: (n) => timestamp(n * 1000n),
      timestampFromNanoseconds: timestamp,
      dateFromDays: (n) => new Date(n * 86400000).toISOString().slice(0, 10),
      stringFromBytes: (bytes) => decoder.decode(bytes),
    },
    onComplete(rows) {
      data = rows;
    },
  });
  if (BigInt(data.length) !== metadata.num_rows) throw new Error(formatError);
  for (const [i, scale] of decimals) {
    for (const row of data) if (row[i] !== null) row[i] = decimal(row[i], scale);
  }
  return { headers, data };
}

function textCell(value: unknown): Cell {
  if (typeof value === "string" && !/[\0\ud800-\udfff]/u.test(value)) return value;
  if (value === null || typeof value === "boolean") return value;
  if (typeof value === "bigint" || (typeof value === "number" && Number.isFinite(value))) return String(value);
  throw new Error("入れ子・バイナリ・不正な文字や数値を含む行は取り込めません。");
}

export async function preview(file: File, format: string, header: boolean, cols: Column[]): Promise<Preview> {
  if (file.size > maxFile) throw new Error("ファイルが大きすぎます。8 MiB 以下で選択してください。");
  const buffer = await file.arrayBuffer();
  let headers: string[], data: unknown[][];
  if (format === "Parquet") {
    ({ headers, data } = await parquetRows(buffer));
  } else {
    const text = utf8().decode(buffer);
    const newline = inspectText(text, format === "CSV");
    if (format === "CSV") {
      const { default: parser } = await import("papaparse");
      const parsed = parser.parse<string[]>(text, { delimiter: ",", newline, preview: 1003 });
      if (parsed.meta.truncated) throw new Error(limit);
      if (parsed.errors.length) throw new Error("CSV の引用符と改行を確認してください。");
      data = parsed.data;
      const last = data.at(-1);
      if (/[\r\n]$/.test(text) && last?.length === 1 && last[0] === "") data.pop();
      headers = header ? ((data.shift() as string[]) ?? []) : cols.map((c) => c.name);
    } else ({ headers, data } = jsonRows(text));
  }
  if (!data.length || data.length > 1000) throw new Error(limit);
  const names = new Set(cols.map((c) => c.name));
  const columns = headers.map((h) => (names.has(h) ? h : h.toUpperCase()));
  if (!columns.length || new Set(columns).size !== columns.length || columns.some((c) => !names.has(c))) {
    throw new Error("列名が重複しているか、テーブルにない列が含まれます。");
  }
  if (cols.some((c) => c.required && !columns.includes(c.name))) throw new Error("NOT NULL 列が不足しています。");
  // 辞書圧縮の同じ値が多数の行で繰り返されると、ファイルの展開サイズを
  // 大幅に超える。全体を JSON 化する前に rows の UTF-8 バイト数を制限する。
  const encoder = new TextEncoder();
  let bytes = 1;
  const rows = data.map((row) => {
    if (row.length !== columns.length) throw new Error("行ごとの列数を確認してください。");
    bytes += 2;
    return row.map((value) => {
      if (typeof value === "string" && value.length > maxBody - bytes) throw new Error(bodyLimit);
      const cell = textCell(value);
      bytes += encoder.encode(JSON.stringify(cell)).byteLength + 1;
      if (bytes > maxBody) throw new Error(bodyLimit);
      return cell;
    });
  });
  return { headers, columns, rows };
}

export async function upload(v: View) {
  const { target, objectId, operationId } = v.params;
  if (!target || !objectId) throw new Error(changed);
  const detail = await details(v, target);
  checkTarget(v, detail.objectId);
  if (!detail.canUpload) throw new Error("取り込みにはテーブルの INSERT 権限が必要です。");
  const schema = (columns: Row[]) =>
    columns.map((c) => ({
      name: String(c.name),
      required: c["null?"] === "N",
      type: String(c.type),
    }));
  const cols = schema(detail.columns);
  const display = target.map((part) => (/^[A-Z_][A-Z0-9_$]*$/.test(part) ? part : quote(part))).join(".");
  const dest = input("", display);
  dest.readOnly = true;
  const format = select(["CSV", "Parquet", "JSON"]);
  const header = select(["1行目", "なし"]);
  const choose = el("input");
  choose.type = "file";
  choose.accept = ".csv,.parquet,.json";
  const drop = el(
    "label",
    "td-drop",
    choose,
    el("strong", "", "ファイルをここにドロップ、またはクリックして選ぶ"),
    el("span", "hint", "CSV・Parquet・JSON（1ファイル）"),
  );
  const selection = el("div", "td-pair");
  const sample = el("div", "panel stack", el("p", "hint", "ファイルを選ぶと、列の対応と先頭の5行を表示します。"));
  const message = el("p", "hint");
  message.setAttribute("role", "status");
  const send = button(operationId ? "同じ操作 ID で再開" : display + " に取り込む", () => submit(), "btn pri");
  const back = button("テーブル詳細に戻る", () => v.go("table", v.params), "link");
  send.disabled = true;
  let selected: File | undefined;
  let payload: { table: Target; object_id: string; columns: string[]; rows: Cell[][] } | undefined;
  let revision = 0,
    busy = false;

  function reset(reason: string) {
    revision++;
    choose.value = "";
    selected = undefined;
    payload = undefined;
    selection.replaceChildren();
    sample.replaceChildren(el("p", "hint", "ファイルを選ぶと、列の対応と先頭の5行を表示します。"));
    send.disabled = true;
    message.textContent = reason;
    drop.classList.remove("over");
  }

  async function load() {
    const current = ++revision;
    const file = selected;
    header.disabled = format.value !== "CSV";
    if (!file) return;
    payload = undefined;
    send.disabled = true;
    sample.replaceChildren();
    message.textContent = "列と行を確認しています…";
    try {
      const result = await preview(file, format.value, header.value === "1行目", cols);
      if (current !== revision || v.signal.aborted) return;
      const data = { table: target!, object_id: objectId!, columns: result.columns, rows: result.rows };
      const size = new TextEncoder().encode(JSON.stringify({ ...data, operation_id: "0".repeat(36) })).byteLength;
      if (size > maxBody) throw new Error(bodyLimit);
      const headings = result.columns.map((name, i) =>
        header.disabled || header.value === "1行目" ? name + " ← " + result.headers[i] : name,
      );
      const left = cols.filter((c) => !result.columns.includes(c.name));
      sample.replaceChildren(
        el("h3", "", "先頭の5行（列の対応）"),
        grid(
          "ファイルのプレビュー",
          headings,
          result.rows.slice(0, 5).map((row) => row.map((c) => (c === null ? null : String(c)))),
        ),
      );
      if (left.length) sample.append(el("p", "note info", "NULL で取り込む列　" + left.map((c) => c.name).join(", ")));
      payload = data;
      message.textContent = result.rows.length.toLocaleString("ja-JP") + " 行を確認しました。";
      send.disabled = !v.session.warehouse;
    } catch (error) {
      if (current !== revision || v.signal.aborted) return;
      message.textContent =
        error instanceof Error && /[ぁ-んァ-ヶ一-龥]/u.test(error.message)
          ? error.message
          : "ファイルの形式、文字コード（UTF-8）、圧縮方式を確認してください。";
      sample.replaceChildren(el("p", "hint", "プレビューできません。"));
    }
  }

  function pick(files: FileList | null) {
    if (busy || !files?.length) return;
    if (files.length !== 1) return reset("ファイルは1つずつ選択してください。");
    const file = files[0]!;
    selected = file;
    const extension = file.name.toLowerCase().split(".").pop();
    format.value = extension === "parquet" ? "Parquet" : extension === "json" ? "JSON" : "CSV";
    selection.replaceChildren(
      el("span", "mono", file.name),
      el("span", "muted", Math.ceil(file.size / 1024) + " KiB"),
      button(
        "外す",
        () => {
          if (!busy) {
            reset("ファイルを外しました。");
            choose.focus();
          }
        },
        "btn sm",
      ),
    );
    void load();
  }

  async function submit() {
    if (busy || !payload || send.disabled || v.signal.aborted) return;
    busy = send.disabled = choose.disabled = format.disabled = header.disabled = true;
    message.textContent = "取り込んでいます…";
    try {
      // プレビュー後に列の意味が変わったら、送信前に選択し直してもらう。
      const current = await read(v, "DESCRIBE TABLE " + detail.name);
      checkTarget(v, current.objectId);
      if (JSON.stringify(schema(records(current))) !== JSON.stringify(cols)) throw new Error(changed);
      v.signal.throwIfAborted();
      const result = await v.client.upload(payload, operationId, v.signal, v.session);
      if (v.signal.aborted) return;
      v.go("table", { target: target!, objectId: objectId! });
      v.notice(display + " に " + result.rows + " 行取り込みました。");
    } catch (e) {
      if (v.signal.aborted) return;
      v.error(e);
      if (e instanceof ApiError && e.operationId) {
        message.textContent = "操作の確認で結果を確かめてください。";
        return; // 結果不明の要求を新しい操作 ID で送り直さない。
      }
      message.textContent = "入力や権限を確認してください。";
      busy = send.disabled = choose.disabled = format.disabled = false;
      header.disabled = format.value !== "CSV";
    }
  }

  choose.onchange = () => pick(choose.files);
  format.onchange = header.onchange = () => void load();
  drop.ondragover = (e) => {
    e.preventDefault();
    if (!busy) drop.classList.add("over");
  };
  drop.ondragleave = () => drop.classList.remove("over");
  drop.ondrop = (e) => {
    e.preventDefault();
    drop.classList.remove("over");
    pick(e.dataTransfer?.files ?? null);
  };
  const left = el("section", "stack", el("div", "panel stack", el("h2", "", "ファイル"), drop, selection, message), sample);
  const right = el(
    "aside",
    "panel stack td-setup",
    field("取り込み先", dest),
    el("div", "line", field("形式", format), field("見出し行", header)),
    el("p", "hint", "一度に1,000行、送信データは256 KiBまで。選択時のテーブル ID で照合します。"),
    el(
      "p",
      "note info",
      "INSERT と同じ認可・検査・監査を通ります。行アクセスポリシーを満たさない行が1行でもあれば、全行を取り消します。",
    ),
    send,
    el(
      "p",
      "hint",
      v.session.warehouse
        ? "ウェアハウス " + v.session.warehouse + " を使います。停止中なら起動することがあります。"
        : "取り込みに使用するウェアハウスを選んでください。",
    ),
    back,
  );
  if (operationId) right.prepend(el("p", "note info", "元と同じファイルと設定で再開します。操作 ID　" + operationId));
  v.root.append(el("div", "td-split", left, right));
}
