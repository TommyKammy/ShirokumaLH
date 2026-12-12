import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { type AuditSql, AuditStore } from "../src/account/audit-store";
import { type AuditEvent, auditEvent } from "../src/audit";

const namespace = "audit_" + "1".repeat(32);
const engineUrl = "https://engine.example/base";
let db: DatabaseSync;
const sql: AuditSql = (text, ...args) => db.prepare(text).all(...args);

function event(): AuditEvent {
  const row = auditEvent("QUERY", "SQL");
  row.end_time = row.start_time;
  return row;
}

beforeEach(() => { db = new DatabaseSync(":memory:"); });
afterEach(() => {
  db.close();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("監査の受付と終端", () => {
  const day = 86_400_000;

  it("受付だけでは配信せず、終端の 1 件だけを送る", async () => {
    const send = vi.fn(async (_rows: AuditEvent[]) => {});
    const store = new AuditStore(sql, { pipeline: { send }, namespace });
    const row = auditEvent("QUERY", "SQL");
    row.query_text = "SELECT ?";
    store.begin(row);
    expect(store.nextDeadline()).toBe(row.start_time + day);
    expect(store.pending()).toBe(false);
    await store.flush();
    expect(send).not.toHaveBeenCalled();
    row.end_time = row.start_time + 17;
    store.enqueue([row]);
    expect(store.nextDeadline()).toBeNull();
    expect(store.pending()).toBe(true);
    await store.flush();
    vi.spyOn(Date, "now").mockReturnValue(row.start_time + day);
    await store.flush();
    expect(send.mock.calls.map(([rows]) => rows)).toEqual([[row]]);
    expect(store.pending()).toBe(false);
  });

  it("Node の SQLite を開き直しても最古の受付から 24 時間後に一度だけ未確定にする", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-audit-"));
    const path = join(dir, "account.sqlite");
    const send = vi.fn(async (_rows: AuditEvent[]) => {});
    const config = { pipeline: { send }, namespace };
    const first = auditEvent("QUERY", "SQL");
    const second = { ...event(), start_time: first.start_time + 1 };
    const clock = vi.spyOn(Date, "now").mockReturnValue(first.start_time + day - 1);
    try {
      db.close();
      db = new DatabaseSync(path);
      const store = new AuditStore(sql, config);
      store.begin(second);
      store.begin(first);
      db.close();
      db = new DatabaseSync(path);
      const reopened = new AuditStore(sql, config);
      expect(reopened.nextDeadline()).toBe(first.start_time + day);
      expect(reopened.pending()).toBe(false);
      await reopened.flush();
      expect(send).not.toHaveBeenCalled();
      clock.mockReturnValue(first.start_time + day);
      expect(reopened.pending()).toBe(true);
      await reopened.flush();
      await reopened.flush();
      expect(reopened.pending()).toBe(false);
      expect(reopened.nextDeadline()).toBe(second.start_time + day);
      expect(send.mock.calls.map(([rows]) => rows)).toEqual([[{
        ...first, end_time: first.start_time, execution_status: "UNKNOWN", error_code: "AUDIT_RESULT_PENDING",
      }]]);
    } finally {
      if (db.isOpen) db.close();
      db = new DatabaseSync(":memory:");
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("未確定の移送後に遅着した終端は、同じ ID で別バッチとして受理する", async () => {
    const row = auditEvent("QUERY", "SQL");
    const offline = new AuditStore(sql, {});
    offline.begin(row);
    vi.spyOn(Date, "now").mockReturnValue(row.start_time + day);
    await expect(offline.flush()).rejects.toThrow();
    expect(offline.nextDeadline()).toBeNull();
    expect(offline.pending()).toBe(true);
    const final = { ...row, end_time: row.start_time + day + 100 };
    offline.enqueue([final]);
    const post = vi.fn(async (_url: URL, _init: RequestInit) => Response.json({ accepted: 1 }));
    vi.stubGlobal("fetch", post);
    const store = new AuditStore(sql, { engineUrl });
    await store.flush();
    await store.flush();
    expect(post.mock.calls.map(([, init]) => JSON.parse(String(init.body)).events)).toEqual([
      [{ ...row, end_time: row.start_time, execution_status: "UNKNOWN", error_code: "AUDIT_RESULT_PENDING" }],
      [final],
    ]);
    expect(store.pending()).toBe(false);
  });

  it("複数行の終端か期限到達の移送に失敗したら、同じ文で削除された先頭の受付も復元する", async () => {
    const send = vi.fn(async (_rows: AuditEvent[]) => {});
    const store = new AuditStore(sql, { pipeline: { send }, namespace });
    const first = event();
    const second = { ...event(), start_time: first.start_time + 1, end_time: first.end_time + 1, query_text: "reject" };
    store.begin(first);
    store.begin(second);
    db.exec(`CREATE TRIGGER reject_second BEFORE INSERT ON audit_outbox
      WHEN json_extract(NEW.payload, '$.query_text') = 'reject'
      BEGIN SELECT RAISE(ABORT, 'forced rollback'); END`);
    expect(() => store.enqueue([first, second])).toThrow("forced rollback");
    expect(store.pending()).toBe(false);
    expect(store.nextDeadline()).toBe(first.start_time + day);
    vi.spyOn(Date, "now").mockReturnValue(second.start_time + day);
    await expect(store.flush()).rejects.toThrow("forced rollback");
    expect(sql("SELECT count(*) AS n FROM audit_outbox")[0]?.n).toBe(0);
    expect(sql("SELECT count(*) AS n FROM audit_inflight")[0]?.n).toBe(2);
    expect(send).not.toHaveBeenCalled();
    db.exec("DROP TRIGGER reject_second");
    await store.flush();
    expect(store.nextDeadline()).toBeNull();
    expect(send.mock.calls[0]?.[0].map(e => e.event_id)).toEqual([first.event_id, second.event_id]);
  });
});

describe("監査の送信待ち SQLite", () => {
  it("空の初回にだけ表を用意し、作り直しても同じ名前空間を使う", async () => {
    const post = vi.fn(async (_url: URL, _init: RequestInit) => Response.json({ accepted: 0 }));
    vi.stubGlobal("fetch", post);
    const store = new AuditStore(sql, { engineUrl });
    const name = await store.flush();
    expect(name).toMatch(/^audit_[a-f0-9]{32}$/);
    expect(await store.flush()).toBe(name);
    expect(post).toHaveBeenCalledTimes(1);
    const [url, init] = post.mock.calls[0]!;
    expect(url.href).toBe(engineUrl + "/v1/audit");
    expect(init.method).toBe("POST");
    expect(JSON.parse(String(init.body))).toEqual({ namespace: name, events: [] });
    expect(await new AuditStore(sql, { engineUrl }).flush()).toBe(name);
    await expect(new AuditStore(sql, { engineUrl, namespace }).flush()).rejects.toThrow("namespace");
  });

  it("応答喪失・受理数不一致では消さず、再起動後に増えた行と混ぜずに再送する", async () => {
    const first = [event(), event()];
    const second = [event()];
    const post = vi.fn(async (_url: URL, _init: RequestInit) => Response.json({ accepted: 1 }))
      .mockRejectedValueOnce(new Error("lost reply"))
      .mockResolvedValueOnce(Response.json({ accepted: 1 }))
      .mockResolvedValueOnce(Response.json({ accepted: 2 }));
    vi.stubGlobal("fetch", post);
    const store = new AuditStore(sql, { engineUrl });
    store.enqueue(first);
    await expect(store.flush()).rejects.toThrow();
    const restarted = new AuditStore(sql, { engineUrl });
    restarted.enqueue(second);
    await expect(restarted.flush()).rejects.toThrow();
    expect(restarted.pending()).toBe(true);
    const name = await restarted.flush();
    expect(post.mock.calls.map(([, init]) => JSON.parse(String(init.body))))
      .toEqual([first, first, first, second].map((events) => ({ namespace: name, events })));
    expect(restarted.pending()).toBe(false);
  });

  it("送信中の flush は合流し、先の送信の成功で後続を消さない", async () => {
    const first = event();
    const second = event();
    let release!: () => void;
    const ready = new Promise<void>((done) => { release = done; });
    const send = vi.fn(async (_rows: AuditEvent[]) => {}).mockImplementationOnce(() => ready);
    const store = new AuditStore(sql, { pipeline: { send }, namespace });
    store.enqueue([first]);
    const a = store.flush();
    await vi.waitFor(() => expect(send).toHaveBeenCalledTimes(1));
    store.enqueue([second]);
    const b = store.flush();
    expect(send).toHaveBeenCalledTimes(1);
    release();
    expect(await Promise.all([a, b])).toEqual([namespace, namespace]);
    expect(send.mock.calls.map(([rows]) => rows)).toEqual([[first], [second]]);
    expect(store.pending()).toBe(false);
  });

  it("空の flush と同時に待機行が増えても、後の flush までに届く", async () => {
    const send = vi.fn(async (_rows: AuditEvent[]) => {});
    const store = new AuditStore(sql, { pipeline: { send }, namespace });
    const empty = store.flush();
    const batch = [event()];
    store.enqueue(batch);
    await Promise.all([empty, store.flush()]);
    expect(send.mock.calls.map(([rows]) => rows)).toEqual([batch]);
    expect(store.pending()).toBe(false);
  });

  it("途中で HTTP エラーなら成功分だけ消し、不正な受理応答でも未送信分を保持する", async () => {
    const post = vi.fn(async (_url: URL, _init: RequestInit) => Response.json({ accepted: 1 }))
      .mockResolvedValueOnce(Response.json({ accepted: 64 }))
      .mockResolvedValueOnce(Response.json({ accepted: 1 }, { status: 503 }))
      .mockResolvedValueOnce(new Response("OK"));
    vi.stubGlobal("fetch", post);
    const store = new AuditStore(sql, { engineUrl, namespace });
    const batch = Array.from({ length: 65 }, event);
    store.enqueue(batch);
    await expect(store.flush()).rejects.toThrow();
    await expect(store.flush()).rejects.toThrow();
    expect(store.pending()).toBe(true);
    expect(await store.flush()).toBe(namespace);
    const sent = post.mock.calls.map(([, init]) => JSON.parse(String(init.body)).events);
    const rest = batch.slice(64);
    expect(sent).toEqual([batch.slice(0, 64), rest, rest, rest]);
    expect(store.pending()).toBe(false);
  });

  it("送信先なし・Pipeline の名前空間なし・不正な名前の場合は保持し、HTTP に迂回しない", async () => {
    const post = vi.fn();
    vi.stubGlobal("fetch", post);
    const batch = [event()];
    const store = new AuditStore(sql, {});
    store.enqueue(batch);
    await expect(store.flush()).rejects.toThrow();
    const send = vi.fn(async (_rows: AuditEvent[]) => {}).mockRejectedValueOnce(new Error("offline"));
    for (const name of [undefined, "audit_OTHER", "audit_" + "A".repeat(32)]) {
      await expect(new AuditStore(sql, { engineUrl, pipeline: { send }, namespace: name }).flush()).rejects.toThrow();
    }
    expect(send).not.toHaveBeenCalled();
    const configured = new AuditStore(sql, { engineUrl, pipeline: { send }, namespace });
    await expect(configured.flush()).rejects.toThrow();
    expect(configured.pending()).toBe(true);
    expect(await configured.flush()).toBe(namespace);
    expect(await configured.flush()).toBe(namespace);
    expect(send.mock.calls.map(([rows]) => rows)).toEqual([batch, batch]);
    expect(configured.pending()).toBe(false);
    expect(post).not.toHaveBeenCalled();
  });

  it("64 行と UTF-8 で 512 KiB の両方を守り、順番を保つ", async () => {
    const send = vi.fn(async (_rows: AuditEvent[]) => {});
    const store = new AuditStore(sql, { pipeline: { send }, namespace });
    const batch = [
      ...Array.from({ length: 64 }, event),
      ...Array.from({ length: 40 }, () => ({ ...event(), query_text: "雪".repeat(8192) })),
    ];
    store.enqueue(batch);
    expect(await store.flush()).toBe(namespace);
    const batches = send.mock.calls.map(([rows]) => rows);
    expect(batches[0]).toHaveLength(64);
    expect(batches.length).toBeGreaterThan(2);
    expect(batches.flat()).toEqual(batch);
    for (const events of batches) {
      expect(Buffer.byteLength(JSON.stringify({ namespace, events }))).toBeLessThanOrEqual(512 * 1024);
    }
  });
});
