// Account DO とネイティブ版の共通送信待ちキュー。保存するのは入口で伏せ字にしたイベントだけ。
import type { AuditEvent } from "../audit";

export type AuditSql = (sql: string, ...values: (string | number)[]) => Record<string, unknown>[];

interface AuditConfig {
  namespace?: string | undefined;
  engineUrl?: string | undefined;
  pipeline?: { send(events: AuditEvent[]): Promise<void> } | undefined;
}

const PENDING_AFTER_MS = 24 * 60 * 60 * 1000;
const BATCH_ROWS = 64;
const BATCH_BYTES = 512 * 1024 - 128; // HTTP の namespace・JSON 外枠を除く

export class AuditStore {
  private sending: Promise<string> | undefined;
  private through = 0;
  private initialized = false;

  constructor(private readonly sql: AuditSql, private readonly config: AuditConfig) {
    // 空になっても seq を再利用しない。送信成功後は行を消すだけで古い cutoff が無効になる。
    sql("CREATE TABLE IF NOT EXISTS audit_outbox (seq INTEGER PRIMARY KEY AUTOINCREMENT, payload TEXT NOT NULL)");
    sql("CREATE TABLE IF NOT EXISTS audit_sink (id INTEGER PRIMARY KEY, namespace TEXT NOT NULL, cutoff INTEGER NOT NULL DEFAULT 0)");
    sql("CREATE TABLE IF NOT EXISTS audit_inflight (event_id TEXT PRIMARY KEY, started_ms INTEGER NOT NULL, payload TEXT NOT NULL)");
    sql("CREATE INDEX IF NOT EXISTS audit_inflight_started ON audit_inflight (started_ms)");
    // 送信待ちへの移動と受付の取り消しは同じ SQLite 文。失敗すれば両方とも戻る。
    sql(`CREATE TRIGGER IF NOT EXISTS audit_outbox_received AFTER INSERT ON audit_outbox
      BEGIN
        DELETE FROM audit_inflight WHERE event_id = json_extract(NEW.payload, '$.event_id');
      END`);
  }

  /** 実行前の受付は送信しない。通常は終端イベント 1 件だけを記録する。 */
  begin(event: AuditEvent): void {
    this.sql("INSERT INTO audit_inflight (event_id, started_ms, payload) VALUES (?, ?, ?)",
      event.event_id, event.start_time, JSON.stringify(event));
  }

  enqueue(events: AuditEvent[]): void {
    // 一つの要求のイベントを単一の SQLite 文で受け付ける。
    if (events.length) this.sql("INSERT INTO audit_outbox (payload) SELECT value FROM json_each(?)", JSON.stringify(events));
  }

  nextDeadline(): number | null {
    const first = this.sql("SELECT started_ms FROM audit_inflight ORDER BY started_ms LIMIT 1")[0];
    return first ? Number(first.started_ms) + PENDING_AFTER_MS : null;
  }

  pending(): boolean {
    if (this.sql("SELECT 1 FROM audit_outbox LIMIT 1").length) return true;
    const deadline = this.nextDeadline();
    return deadline !== null && deadline <= Date.now();
  }

  async flush(): Promise<string> {
    // 終端を受け取れないまま 24 時間。実行の失敗や終了時刻を推測しない。
    // 同じ event_id の確定結果が後から届いた場合の優先順位は履歴側で解決する。
    this.sql(`INSERT INTO audit_outbox (payload)
      SELECT json_set(payload, '$.execution_status', 'UNKNOWN', '$.error_code', 'AUDIT_RESULT_PENDING',
                      '$.end_time', started_ms)
      FROM audit_inflight WHERE started_ms <= ? ORDER BY started_ms, event_id`, Date.now() - PENDING_AFTER_MS);
    // 併走する flush は既存の送信に合流し、送る範囲だけを延ばす。
    this.through = Number(this.sql("SELECT MAX(seq) AS n FROM audit_outbox")[0]?.n ?? 0);
    return this.sending ??= Promise.resolve().then(() => this.drain());
  }

  private destination(): { name: string; cutoff: number } {
    const { namespace, pipeline, engineUrl } = this.config;
    if (pipeline ? !namespace : !engineUrl) throw new Error("Missing audit destination.");
    const sink = this.sql("SELECT namespace, cutoff FROM audit_sink WHERE id = 1")[0];
    const name = String(sink?.namespace ?? namespace ?? "audit_" + crypto.randomUUID().replaceAll("-", ""));
    if (!/^audit_[0-9a-f]{32}$/.test(name)) throw new Error("Invalid audit namespace.");
    if (namespace !== undefined && namespace !== name) throw new Error("Audit namespace changed.");
    if (!sink) this.sql("INSERT INTO audit_sink (id, namespace) VALUES (1, ?)", name);
    return { name, cutoff: Number(sink?.cutoff ?? 0) };
  }

  private nextCutoff(previous: number): number | null {
    // 本文を一度に読み込み過ぎないよう、先に UTF-8 のバイト数で送信範囲を決める。
    const rows = this.sql(
      `SELECT seq, length(CAST(payload AS BLOB)) AS bytes, json_extract(payload, '$.event_id') AS id
       FROM audit_outbox WHERE seq <= ? ORDER BY seq LIMIT ?`,
      this.through, BATCH_ROWS,
    );
    if (!rows[0]) return null;
    if (Number(rows[0].seq) <= previous) return previous;
    let cutoff = previous;
    let total = 0;
    const ids = new Set<string>();
    for (const row of rows) {
      const bytes = Number(row.bytes) + 1;
      // 未確定と遅着の終端がともに残っても、同じ ID はネイティブ版の同一バッチに入れない。
      const id = String(row.id);
      if (ids.has(id) || (total > 0 && total + bytes > BATCH_BYTES)) break;
      ids.add(id);
      total += bytes;
      cutoff = Number(row.seq);
    }
    // 応答喪失や再起動の後に行が増えても、同じ内容・順序で再送する。
    this.sql("UPDATE audit_sink SET cutoff = ? WHERE id = 1", cutoff);
    return cutoff;
  }

  private async drain(): Promise<string> {
    try {
      const { pipeline } = this.config;
      const { name, cutoff } = this.destination();
      for (;;) {
        const end = this.nextCutoff(cutoff);
        if (end === null) {
          if (this.initialized || pipeline) return name;
          await this.post(name, []); // 初めての履歴参照。イベントがなくても表を作る。
        } else {
          const events = this.sql("SELECT payload FROM audit_outbox WHERE seq <= ? ORDER BY seq", end)
            .map((row) => JSON.parse(String(row.payload)) as AuditEvent);
          if (pipeline) await pipeline.send(events);
          else await this.post(name, events);
          this.sql("DELETE FROM audit_outbox WHERE seq <= ?", end);
        }
        this.initialized = true;
      }
    } finally {
      // 空判定から合流の解除までに別の flush を挟まない。
      this.sending = undefined;
    }
  }

  private async post(namespace: string, events: AuditEvent[]): Promise<void> {
    const base = this.config.engineUrl!;
    const res = await fetch(new URL("v1/audit", base.endsWith("/") ? base : base + "/"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ namespace, events }),
      redirect: "manual",
      signal: AbortSignal.timeout(30_000),
    });
    if (res.ok && (await res.json() as { accepted?: number } | null)?.accepted === events.length) return;
    await res.body?.cancel().catch(() => {});
    throw new Error("Audit delivery not acknowledged.");
  }
}
