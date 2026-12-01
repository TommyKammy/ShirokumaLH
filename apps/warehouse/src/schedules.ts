// ウェアハウスDOの予定（連続稼働の上限と、Budget DOへの報告）。DOのalarmは1つなので、予定の一覧を
// ストレージに置き、alarmで期限の来たものを実行する。
//
// 予定は、そのコールバックが成功してから消す。DOがコールバックの途中で再起動したり、コールバックが例外を
// 投げたりしても、予定は残り、次のalarm（再試行を含む）でもう一度実行される。報告の連鎖が途切れると、
// 停止スイッチが連続稼働の上限まで効かなくなるため。
import type { Callback } from "./controller";

export interface ScheduleEntry {
  id: string;
  at: number;
  callback: Callback;
  leaseId: string;
}

/** 失敗したコールバックをもう一度実行するまでの間隔。 */
export const RETRY_MS = 10_000;

export interface ScheduleStore {
  list(): Promise<ScheduleEntry[]>;
  save(list: ScheduleEntry[]): Promise<void>;
  setAlarm(at: number): Promise<void>;
  deleteAlarm(): Promise<void>;
}

export async function addSchedule(
  store: ScheduleStore,
  entry: Omit<ScheduleEntry, "id">,
  newId: () => string = () => crypto.randomUUID(),
): Promise<void> {
  const list = await store.list();
  list.push({ ...entry, id: newId() });
  await store.save(list);
  await store.setAlarm(Math.min(...list.map((s) => s.at)));
}

/**
 * 終わった稼働の予定を消し、alarmを置き直す。古い稼働のalarmもDOを動かし、次の稼働のアイドル停止を遅らせるため。
 */
export async function cancelSchedules(store: ScheduleStore, leaseId: string): Promise<void> {
  const list = await store.list();
  const rest = list.filter((s) => s.leaseId !== leaseId);
  if (rest.length === list.length) return;
  await store.save(rest);
  if (rest.length > 0) await store.setAlarm(Math.min(...rest.map((s) => s.at)));
  else await store.deleteAlarm();
}

/**
 * 期限の来た予定を古い順に1つずつ実行する。成功したら消し、失敗したら `RETRY_MS` 後に回して次へ進む。
 * 最後に、残った予定の最も早い時刻にalarmを置く。
 */
export async function runDueSchedules(
  store: ScheduleStore,
  run: (entry: ScheduleEntry) => Promise<void>,
  now: () => number,
): Promise<void> {
  const due = (await store.list()).filter((s) => s.at <= now()).sort((a, b) => a.at - b.at);
  for (const entry of due) {
    // 前のコールバックが稼働を終え、その予定を消していることがある。
    if (!(await store.list()).some((s) => s.id === entry.id)) continue;
    let ok = true;
    try {
      await run(entry);
    } catch (e) {
      ok = false;
      console.error(`warehouse: scheduled ${entry.callback} failed; retrying`, e);
    }
    // 実行中に予定が足されていることがあるので、読み直してから、この予定だけを消すか後ろに回す。
    const list = await store.list();
    const next = ok
      ? list.filter((s) => s.id !== entry.id)
      : list.map((s) => (s.id === entry.id ? { ...s, at: now() + RETRY_MS } : s));
    await store.save(next);
  }
  const rest = await store.list();
  if (rest.length > 0) await store.setAlarm(Math.min(...rest.map((s) => s.at)));
  else await store.deleteAlarm();
}
