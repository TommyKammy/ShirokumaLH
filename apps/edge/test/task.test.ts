import { afterEach, describe, expect, it, vi } from "vitest";
import type { AuditEvent } from "../src/audit";
import type { Entry, InsertEngineRequest } from "../src/core/types";
import { Harness, errorCode, standardSetup } from "./harness";

afterEach(() => {
  vi.restoreAllMocks();
});

const PROFILE = JSON.stringify({
  route: "warehouse",
  access: {
    direct: [{ objectDomain: "TABLE", objectName: "SALES.RAW.ORDERS", columns: [{ columnName: "ID" }, { columnName: "EMAIL" }] }],
    base: [],
    modified: [{ objectDomain: "TABLE", objectName: "SALES.RAW.DST", columns: [{ columnName: "ID" }, { columnName: "EMAIL" }] }],
  },
});

function taskAudit(events: AuditEvent[]): AuditEvent[] {
  // Control-plane SQL statements reuse query_id as event_id; Task audits carry a
  // stable query_id distinct from both the event ID and the run (operation) ID.
  return events.filter((event) =>
    event.event_type === "QUERY" &&
    event.operation_id !== "" &&
    event.query_id !== "" &&
    event.query_id !== event.event_id);
}

function taskPending(h: Harness): { runs: string[]; audits?: string[] } {
  return h.account["state"]().call({ op: "task_pending" });
}

function taskInsert(profile = PROFILE, outcome: "committed" | "unknown" = "committed") {
  const state = { sends: 0, reconciles: 0 };
  const insert = {
    insertStep: async (_warehouse: string, request: InsertEngineRequest) => {
      if (request.stage === "inspect") {
        return JSON.stringify({
          namespace: request.namespace,
          table: request.table,
          schema_id: 0,
          snapshot_id: null,
          table_uuid: "task-fixture",
          prefixes: ["task/data"],
          ...(request.request === undefined
            ? {}
            : { input: { request: request.request, plan: "{}" } }),
        });
      }
      if (request.stage === "prepare") {
        const operation = request.operation;
        const marker = `shirokuma.op.${operation.replaceAll("-", "")}.0`;
        return JSON.stringify({
          rows: "1",
          profile,
          body: JSON.stringify({
            updates: [{
              action: "add-snapshot",
              snapshot: {
                "snapshot-id": 7,
                "parent-snapshot-id": null,
                "schema-id": 0,
                "timestamp-ms": 1700000000000,
                summary: { [marker]: "insert", "added-files-size": "128" },
              },
            }],
          }),
        });
      }
      if (request.stage === "check_ctas_mappings") return "true";
      if (request.stage === "send") {
        state.sends++;
        return outcome === "unknown"
          ? '{"kind":"unknown"}'
          : JSON.stringify({
              kind: "committed",
              version: { table_uuid: "task-fixture", schema_id: 0, snapshot_id: 7 },
            });
      }
      throw new Error("Unexpected task insert step: " + request.stage);
    },
    reconcileData: async () => {
      state.reconciles++;
      return JSON.stringify({
        kind: "committed",
        version: { table_uuid: "task-fixture", schema_id: 0, snapshot_id: 7 },
      });
    },
  };
  return { insert, state };
}

describe("Task", () => {
  it("definitions, dependencies and state follow the contract", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    await h.all(admin, "CREATE TABLE dst (id NUMBER)");
    expect(await errorCode(await h.sql(admin, "EXECUTE TASK missing"))).toBe("OBJECT_NOT_FOUND");
    expect(await errorCode(await h.sql(admin, "CREATE TASK bad WAREHOUSE = wh SCHEDULE = '0 MINUTES' AS INSERT INTO dst VALUES (1)"))).toBe("INVALID_PARAMETER_VALUE");
    await h.ok(admin, "CREATE TASK parent WAREHOUSE = wh AS INSERT INTO dst VALUES (1)");
    await h.ok(admin, "CREATE TASK child WAREHOUSE = wh AFTER parent AS INSERT INTO dst VALUES (2)");
    expect(await errorCode(await h.sql(admin, "DROP TASK parent"))).toBe("OBJECT_HAS_DEPENDENTS");
    expect(await errorCode(await h.sql(admin, "EXECUTE TASK child"))).toBe("INVALID_PARAMETER_VALUE");
    expect(await errorCode(await h.sql(alice, "ALTER TASK parent RESUME"))).toBe("OBJECT_NOT_FOUND");
    await h.ok(admin, "ALTER TASK child RESUME");
    await h.ok(admin, "DROP TASK child");
    expect((await h.sql(admin, "DROP TASK parent")).status).toBe(200);
  });

  it("WHEN false is SKIPPED without starting the warehouse and replays from the journal", async () => {
    const audit: AuditEvent[] = [];
    const h = new Harness({
      audit: async (entries) => {
        audit.push(...entries);
        return { ok: null };
      },
    });
    const { admin } = await standardSetup(h);
    const physical = h.account["physical"];
    let inspected = 0;
    physical.streamSource = async () => {
      inspected++;
      return {
        table_uuid: "00000000-0000-0000-0000-000000000901",
        snapshot_id: "1",
        schema_id: 0,
      };
    };
    await h.all(
      admin,
      `CREATE TABLE dst (id NUMBER);
       CREATE STREAM changes ON TABLE orders;
       CREATE TASK t WAREHOUSE = wh WHEN SYSTEM$STREAM_HAS_DATA('changes') AS INSERT INTO dst SELECT id FROM changes`,
    );
    expect(inspected).toBe(1);
    audit.length = 0;
    await h.ok(admin, "EXECUTE TASK t");
    expect(inspected).toBe(1);
    expect(h.engine("wh").starts).toBe(0);
    const steps = h.log.entries.filter((e) => e.type === "task_step");
    expect(steps).toHaveLength(1);
    expect(steps[0]).toMatchObject({ type: "task_step", action: { stage: "skip" } });
    expect(h.log.entries.some((e) => e.type === "admit_insert" || e.type === "insert_step")).toBe(false);
    expect(taskAudit(audit)).toHaveLength(0);
    // 再起動は台帳から同じ状態を作り、履歴を消さない。
    h.restartAccount();
    await h.account.taskTick();
    expect(taskAudit(audit)).toHaveLength(0);
    expect(h.log.entries.filter((e) => e.type === "task_step")).toHaveLength(1);
    expect((await h.sql(admin, "SELECT 1")).status).toBe(200);
  });

  it("emits one correct audit per successful manual and child Task with profile, owner, warehouse and redacted SQL", async () => {
    const audit: AuditEvent[] = [];
    const { insert, state } = taskInsert();
    const h = new Harness({
      audit: async (entries) => {
        audit.push(...entries);
        return { ok: null };
      },
      insert,
    });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      `CREATE TABLE sales.raw.dst (id NUMBER, email VARCHAR);
       CREATE TABLE sales.raw.counts (n NUMBER);
       CREATE TASK task_parent WAREHOUSE = wh AS
         INSERT INTO sales.raw.dst SELECT id, email FROM sales.raw.orders WHERE email = 'secret@example.com';
       CREATE TASK task_child WAREHOUSE = wh AFTER task_parent AS INSERT INTO sales.raw.counts VALUES (1);
       ALTER TASK task_child RESUME`,
    );
    audit.length = 0;
    await h.ok(admin, "EXECUTE TASK task_parent");
    const events = taskAudit(audit);
    expect(events).toHaveLength(2);
    expect(state.sends).toBe(2);
    for (const event of events) {
      expect(event).toMatchObject({
        event_type: "QUERY",
        route: "SQL",
        execution_status: "SUCCESS",
        error_code: "",
        user_name: "ACCOUNTADMIN",
        role_name: "ACCOUNTADMIN",
        warehouse_name: "WH",
        profile: PROFILE,
        bytes_scanned: -1,
        object_name: "",
        grantee_name: "",
        privilege: "",
      });
      expect(event.warehouse_id).toMatch(/^[0-9a-f]{32}$/);
      expect(event.user_id).toMatch(/^[0-9a-f]{32}$/);
      expect(event.query_id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i);
      expect(event.operation_id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i);
      expect(event.query_id).not.toBe(event.operation_id);
      expect(event.query_text).not.toContain("secret@example.com");
      expect(event.query_text).toContain("?");
      expect(event.end_time).toBeGreaterThanOrEqual(event.start_time);
      expect(event.event_id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/);
    }
    expect(new Set(events.map((e) => e.event_id)).size).toBe(2);
    expect(new Set(events.map((e) => e.query_id)).size).toBe(2);
    const parent = events.find((e) => e.query_text.includes("sales.raw.dst"));
    const child = events.find((e) => e.query_text.includes("sales.raw.counts"));
    expect(parent).toBeTruthy();
    expect(child).toBeTruthy();
    expect(parent?.query_text).not.toContain("secret@example.com");
    // A later tick does not duplicate the acknowledged audits.
    await h.account.taskTick();
    await h.account.taskTick();
    expect(taskAudit(audit)).toHaveLength(2);
  });

  it("persists profile before send and reconciles a lost response after restart into one audit", async () => {
    const audit: AuditEvent[] = [];
    const { insert, state } = taskInsert(PROFILE, "unknown");
    const h = new Harness({
      audit: async (entries) => {
        audit.push(...entries);
        return { ok: null };
      },
      insert,
    });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      `CREATE TABLE sales.raw.dst (id NUMBER, email VARCHAR);
       CREATE TASK task_lost WAREHOUSE = wh AS
         INSERT INTO sales.raw.dst SELECT id, email FROM sales.raw.orders WHERE email = 'secret@example.com'`,
    );
    audit.length = 0;
    await h.ok(admin, "EXECUTE TASK task_lost");
    expect(state.sends).toBe(1);
    expect(state.reconciles).toBe(0);
    expect(taskAudit(audit)).toHaveLength(0);
    // The profile is journaled before the prepared child and before the send claim.
    const entries = h.log.entries;
    const profileIndex = entries.findIndex((e) => e.type === "insert_step" && e.action.stage === "task_profile");
    const preparedIndex = entries.findIndex((e) =>
      e.type === "insert_step" && (e.action.stage === "prepared" || e.action.stage === "prepared_status"));
    const claimIndex = entries.findIndex((e) => e.type === "insert_step" && e.action.stage === "claim");
    expect(profileIndex).toBeGreaterThanOrEqual(0);
    expect(profileIndex).toBeLessThan(preparedIndex);
    expect(preparedIndex).toBeLessThan(claimIndex);

    h.restartAccount();
    await h.account.taskTick();
    expect(state.reconciles).toBe(1);
    const events = taskAudit(audit);
    expect(events).toHaveLength(1);
    expect(events[0]).toMatchObject({
      execution_status: "SUCCESS",
      error_code: "",
      user_name: "ACCOUNTADMIN",
      role_name: "ACCOUNTADMIN",
      warehouse_name: "WH",
      profile: PROFILE,
    });
    expect(events[0]!.query_text).not.toContain("secret@example.com");
    const queryId = events[0]!.query_id;
    const runId = events[0]!.operation_id;
    await h.account.taskTick();
    await h.account.taskTick();
    const repeated = taskAudit(audit);
    expect(repeated).toHaveLength(1);
    expect(repeated[0]!.query_id).toBe(queryId);
    expect(repeated[0]!.operation_id).toBe(runId);
    expect(state.reconciles).toBe(1);
  });

  it("records a failed Task once without a false success audit", async () => {
    const audit: AuditEvent[] = [];
    const h = new Harness({
      audit: async (entries) => {
        audit.push(...entries);
        return { ok: null };
      },
    });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      `CREATE TABLE sales.raw.dst (id NUMBER);
       CREATE TASK task_bad WAREHOUSE = wh AS INSERT INTO sales.raw.dst VALUES (1);
       DROP TABLE sales.raw.dst`,
    );
    audit.length = 0;
    await h.ok(admin, "EXECUTE TASK task_bad");
    const events = taskAudit(audit);
    expect(events).toHaveLength(1);
    expect(events[0]).toMatchObject({
      execution_status: "FAIL",
      error_code: "OBJECT_NOT_FOUND",
      user_name: "ACCOUNTADMIN",
      role_name: "ACCOUNTADMIN",
      warehouse_name: "WH",
      profile: JSON.stringify({ route: "warehouse" }),
    });
    expect(events.some((e) => e.execution_status === "SUCCESS")).toBe(false);
    await h.account.taskTick();
    expect(taskAudit(audit)).toHaveLength(1);
  });

  it("acks a terminal Task audit even when no audit sink is attached", async () => {
    const audit: AuditEvent[] = [];
    const { insert, state } = taskInsert();
    const h = new Harness({
      insert,
      auditPipe: (event) => {
        audit.push(event);
      },
    });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      `CREATE TABLE sales.raw.dst (id NUMBER, email VARCHAR);
       CREATE TASK task_silent WAREHOUSE = wh AS
         INSERT INTO sales.raw.dst SELECT id, email FROM sales.raw.orders`,
    );
    Reflect.deleteProperty(h.account, "auditPipe");

    await h.ok(admin, "EXECUTE TASK task_silent");
    expect(state.sends).toBe(1);
    expect(audit).toEqual([]);
    expect(taskPending(h).audits).toEqual([]);
    expect(h.log.entries.some((entry) =>
      entry.type === "insert_step" && entry.action.stage === "task_audit_ack")).toBe(true);
    await h.account.taskTick();
    expect(state.sends).toBe(1);
    expect(taskPending(h).audits).toEqual([]);
  });

  it("defers a Task audit without ack when the sink fails and retries it with the same ID after restart", async () => {
    const warnings: string[] = [];
    vi.spyOn(console, "warn").mockImplementation((...args) => warnings.push(args.map(String).join(" ")));
    const audit: AuditEvent[] = [];
    const saved = new Map<string, AuditEvent>();
    const clock = { now: Date.now() };
    let fail = true;
    const { insert, state } = taskInsert();
    const h = new Harness({
      insert,
      clock: () => clock.now,
      auditPipe: (event) => {
        audit.push(structuredClone(event));
        if (fail) {
          fail = false;
          throw new Error("task sink failure secret");
        }
        saved.set(event.event_id, structuredClone(event));
      },
    });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      `CREATE TABLE sales.raw.dst (id NUMBER, email VARCHAR);
       CREATE TASK task_deferred WAREHOUSE = wh AS
         INSERT INTO sales.raw.dst SELECT id, email FROM sales.raw.orders`,
    );

    await h.ok(admin, "EXECUTE TASK task_deferred");
    expect(state.sends).toBe(1);
    expect(audit).toHaveLength(1);
    expect(saved.size).toBe(0);
    expect(taskPending(h).audits).toHaveLength(1);
    expect(warnings.some((line) => line.includes("task_audit_deferred"))).toBe(true);
    expect(h.log.entries.some((entry) =>
      entry.type === "insert_step" && entry.action.stage === "task_audit_ack")).toBe(false);

    const firstAt = clock.now;
    clock.now = firstAt + 2_500;
    h.restartAccount();
    expect(state.sends).toBe(1);
    expect(audit).toHaveLength(2);
    expect(audit[1]!.event_id).toBe(audit[0]!.event_id);
    expect(audit[1]!.query_id).toBe(audit[0]!.query_id);
    expect(audit[1]!.operation_id).toBe(audit[0]!.operation_id);
    expect(audit[1]!.profile).toBe(PROFILE);
    expect(saved.get(audit[1]!.event_id)?.execution_status).toBe("SUCCESS");
    expect(taskPending(h).audits).toEqual([]);
    expect(h.log.entries.at(-1)).toMatchObject({
      type: "insert_step",
      action: { stage: "task_audit_ack" },
    });
  });

  it("resends a Task audit after ack failure with the send-time end and the same ID", async () => {
    const warnings: string[] = [];
    vi.spyOn(console, "warn").mockImplementation((...args) => warnings.push(args.map(String).join(" ")));
    const audit: AuditEvent[] = [];
    const clock = { now: Date.now() };
    const { insert, state } = taskInsert();
    const h = new Harness({
      insert,
      clock: () => clock.now,
      auditPipe: (event) => {
        audit.push(structuredClone(event));
      },
    });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      `CREATE TABLE sales.raw.dst (id NUMBER, email VARCHAR);
       CREATE TASK task_ack_retry WAREHOUSE = wh AS
         INSERT INTO sales.raw.dst SELECT id, email FROM sales.raw.orders`,
    );
    const originalAppend = h.log.append.bind(h.log);
    let failAck = true;
    h.log.append = (version: number, entry: Entry) => {
      if (failAck && entry.type === "insert_step" && entry.action.stage === "task_audit_ack") {
        failAck = false;
        throw new Error("task ack-only failure secret");
      }
      originalAppend(version, entry);
    };

    const firstAt = clock.now + 1_000;
    clock.now = firstAt;
    await h.ok(admin, "EXECUTE TASK task_ack_retry");
    expect(state.sends).toBe(1);
    expect(audit).toHaveLength(1);
    expect(audit[0]!.execution_status).toBe("SUCCESS");
    expect(audit[0]!.start_time).toBe(firstAt);
    expect(audit[0]!.end_time).toBe(firstAt);
    expect(taskPending(h).audits).toHaveLength(1);
    expect(warnings.some((line) => line.includes("task_audit_ack_failed"))).toBe(true);

    const secondAt = firstAt + 5_000;
    clock.now = secondAt;
    await h.account.taskTick();
    expect(state.sends).toBe(1);
    expect(audit).toHaveLength(2);
    expect(audit[1]!.event_id).toBe(audit[0]!.event_id);
    expect(audit[1]!.query_id).toBe(audit[0]!.query_id);
    expect(audit[1]!.profile).toBe(PROFILE);
    expect(audit[1]!.start_time).toBe(firstAt);
    expect(audit[1]!.end_time).toBe(secondAt);
    expect(taskPending(h).audits).toEqual([]);
    expect(h.log.entries.at(-1)).toMatchObject({
      type: "insert_step",
      action: { stage: "task_audit_ack" },
    });
    await h.account.taskTick();
    expect(audit).toHaveLength(2);
  });
});
