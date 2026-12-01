// ウェアハウスDOの予定（schedules.ts）。予定はコールバックが成功するまで消さない。
import { describe, expect, it } from "vitest";
import { RETRY_MS, addSchedule, cancelSchedules, runDueSchedules, type ScheduleEntry, type ScheduleStore } from "../src/schedules";

function memoryStore() {
  let list: ScheduleEntry[] = [];
  const alarms: number[] = [];
  const store: ScheduleStore = {
    list: async () => list.map((s) => ({ ...s })),
    save: async (l) => {
      list = l.map((s) => ({ ...s }));
    },
    setAlarm: async (at) => {
      alarms.push(at);
    },
    deleteAlarm: async () => {
      alarms.push(-1);
    },
  };
  return { store, alarms, entries: () => list };
}

let n = 0;
const id = () => `s${++n}`;

describe("予定", () => {
  it("成功した予定だけを消し、残りの最も早い時刻にalarmを置く", async () => {
    const m = memoryStore();
    await addSchedule(m.store, { at: 100, callback: "heartbeat", leaseId: "L" }, id);
    await addSchedule(m.store, { at: 900, callback: "enforceMaxRun", leaseId: "L" }, id);
    const ran: string[] = [];
    await runDueSchedules(m.store, async (s) => void ran.push(s.callback), () => 200);
    expect(ran).toEqual(["heartbeat"]);
    expect(m.entries().map((s) => s.callback)).toEqual(["enforceMaxRun"]);
    expect(m.alarms.at(-1)).toBe(900);
  });

  it("コールバックが失敗したら予定を残して後に回し、ほかの予定は続けて実行する", async () => {
    const m = memoryStore();
    await addSchedule(m.store, { at: 100, callback: "heartbeat", leaseId: "L" }, id);
    await addSchedule(m.store, { at: 150, callback: "enforceMaxRun", leaseId: "L" }, id);
    const ran: string[] = [];
    await runDueSchedules(
      m.store,
      async (s) => {
        ran.push(s.callback);
        if (s.callback === "heartbeat") throw new Error("budget unreachable");
      },
      () => 200,
    );
    expect(ran).toEqual(["heartbeat", "enforceMaxRun"]);
    expect(m.entries()).toMatchObject([{ callback: "heartbeat", at: 200 + RETRY_MS }]);
    expect(m.alarms.at(-1)).toBe(200 + RETRY_MS);
  });

  it("コールバックの途中でDOが再起動しても、次のalarmでもう一度実行する", async () => {
    const m = memoryStore();
    await addSchedule(m.store, { at: 100, callback: "heartbeat", leaseId: "L" }, id);
    // 1回目: コールバックが終わらないまま（DOの再起動）
    void runDueSchedules(m.store, () => new Promise<void>(() => {}), () => 200);
    await new Promise((r) => setTimeout(r, 0));
    expect(m.entries()).toHaveLength(1);
    // alarmの再試行
    const ran: string[] = [];
    await runDueSchedules(m.store, async (s) => void ran.push(s.callback), () => 300);
    expect(ran).toEqual(["heartbeat"]);
    expect(m.entries()).toEqual([]);
  });

  it("コールバックが足した次の予定は残る", async () => {
    const m = memoryStore();
    await addSchedule(m.store, { at: 100, callback: "heartbeat", leaseId: "L" }, id);
    await runDueSchedules(
      m.store,
      (s) => addSchedule(m.store, { at: 160_000, callback: s.callback, leaseId: s.leaseId }, id),
      () => 200,
    );
    expect(m.entries()).toMatchObject([{ callback: "heartbeat", at: 160_000 }]);
    expect(m.alarms.at(-1)).toBe(160_000);
  });

  it("終わった稼働の予定を消し、残りに合わせてalarmを置き直す。なくなればalarmを消す", async () => {
    const m = memoryStore();
    await addSchedule(m.store, { at: 90, callback: "heartbeat", leaseId: "old" }, id);
    await addSchedule(m.store, { at: 900, callback: "enforceMaxRun", leaseId: "old" }, id);
    await addSchedule(m.store, { at: 140, callback: "heartbeat", leaseId: "new" }, id);
    await cancelSchedules(m.store, "old");
    expect(m.entries().map((e) => e.leaseId)).toEqual(["new"]);
    expect(m.alarms.at(-1)).toBe(140);
    await cancelSchedules(m.store, "new");
    expect(m.entries()).toEqual([]);
    expect(m.alarms.at(-1)).toBe(-1);
  });

  it("前のコールバックが消した予定は実行しない", async () => {
    const m = memoryStore();
    await addSchedule(m.store, { at: 1, callback: "heartbeat", leaseId: "a" }, id);
    await addSchedule(m.store, { at: 2, callback: "enforceMaxRun", leaseId: "a" }, id);
    const ran: string[] = [];
    await runDueSchedules(
      m.store,
      async (e) => {
        ran.push(e.callback);
        await cancelSchedules(m.store, e.leaseId);
      },
      () => 10,
    );
    expect(ran).toEqual(["heartbeat"]);
    expect(m.entries()).toEqual([]);
  });
});
