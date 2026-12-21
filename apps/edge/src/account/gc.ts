// Internal maintenance channel only. The warehouse client never supplies a
// physical path, a retention cutoff or a list of live tables.
import { edgeError } from "../core/wasm";

export type Inventory =
  | { busy: true }
  | {
      generation: number;
      targets: unknown[];
      roots: string[];
      locked: boolean;
      now: number;
    };
export type GCReport = {
  storage_bytes: string;
  expired: number;
  unregistered: number;
  deleted: number;
  deferred: number;
  roots: string[];
};
export type GCRequest =
  { stage: "plan"; inventory: Inventory } | { stage: "sweep"; inventory: Inventory; plan: unknown };
export type Transport = (request: GCRequest) => Promise<GCReport | { roots: string[] }>;

type SQL = (sql: string, ...args: string[]) => Record<string, unknown>[];

// The lease covers every pin of the query, including mapping and view pins.
// A lost acknowledgement must not turn into permission to reclaim a snapshot.
export class Readers {
  constructor(private readonly sql: SQL) {
    sql("CREATE TABLE IF NOT EXISTS gc_readers (query_id TEXT PRIMARY KEY)");
    // Older leases have no proof of ownership. Leave them protected.
    if (!sql("PRAGMA table_info(gc_readers)").some((c) => c.name === "owner")) {
      sql("ALTER TABLE gc_readers ADD COLUMN owner TEXT");
    }
    sql("CREATE INDEX IF NOT EXISTS gc_reader_owner ON gc_readers(owner)");
  }
  pending(owner: string): string[] {
    return this.sql("SELECT query_id FROM gc_readers WHERE owner=?", owner).map((row) => String(row.query_id));
  }
  lease(query: string, active: boolean, owner = "") {
    if (active) this.sql("INSERT INTO gc_readers(query_id, owner) VALUES(?, ?)", query, owner);
    else this.sql("DELETE FROM gc_readers WHERE query_id=?", query);
  }
  busy() {
    return this.sql("SELECT 1 FROM gc_readers LIMIT 1").length !== 0;
  }
}

export class Maintenance {
  private running = false;
  private fenced = false;
  constructor(readonly readers: Readers) {}
  lease(query: string, active: boolean, owner?: string) {
    if (active && this.fenced) throw edgeError("CATALOG_VERSION_CHANGED", "Maintenance in progress");
    this.readers.lease(query, active, owner);
  }

  async collect(
    snapshot: () => Inventory,
    checkpoint: (generation: number, now: number, roots: string[], finish: boolean, storage?: string) => void,
    send: Transport,
  ) {
    if (this.running || this.readers.busy()) return { busy: true };
    this.running = true;
    try {
      const inventory = snapshot();
      if ("busy" in inventory) return { busy: true };
      this.fenced = inventory.locked;
      const plan = await send({ stage: "plan", inventory });
      if (this.readers.busy()) return { busy: true };
      let generation = inventory.generation;
      if (!inventory.locked) {
        // The checkpoint atomically verifies generation, purges logical
        // tombstones and persists roots BEFORE any destructive request.
        checkpoint(generation, inventory.now, plan.roots, false);
        ++generation;
        this.fenced = true;
      }
      // Never replay an old delete list. A restarted coordinator requests a
      // fresh plan from the journal and scans all current references again.
      const result = await send({ stage: "sweep", inventory, plan });
      if (!("deleted" in result)) throw Error("Invalid GC response");
      checkpoint(generation, inventory.now, result.roots, true, result.storage_bytes);
      this.fenced = false;
      return result;
    } finally {
      this.running = false;
    }
  }
}
