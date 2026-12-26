// ウェアハウスDOの起動・停止の規則（計画06b）。Budget DOとContainerは差し替える。
import { describe, expect, it } from "vitest";
import { BudgetPolicy, DEFAULT_CONFIG, type BudgetConfig, type Lease, type LedgerStore } from "../src/budget";
import {
  HEARTBEAT_SECONDS,
  WarehouseController,
  type BudgetClient,
  type Callback,
  type StoredLease,
} from "../src/controller";

class MemoryLedger implements LedgerStore {
  leases = new Map<string, Lease>();
  halted = false;
  leasesOverlapping(from: number) {
    return [...this.leases.values()].filter((l) => (l.endedAt ?? l.expiresAt) > from).map((l) => ({ ...l }));
  }
  insert(l: Lease) {
    this.leases.set(l.id, { ...l });
  }
  end(id: string, at: number) {
    const l = this.leases.get(id);
    if (l && l.endedAt === null) l.endedAt = at;
  }
  get(id: string) {
    const l = this.leases.get(id);
    return l ? { ...l } : null;
  }
  getHalted() {
    return this.halted;
  }
  setHalted(h: boolean) {
    this.halted = h;
  }
}

const T0 = Date.UTC(2026, 11, 10, 12, 0, 0);

function harness(
  opts: {
    budget?: BudgetClient;
    startFails?: boolean;
    launchThenFail?: boolean;
    slowStart?: boolean;
    config?: Partial<BudgetConfig>;
  } = {},
) {
  let now = T0;
  const ledger = new MemoryLedger();
  const makePolicy = (config: Partial<BudgetConfig> = {}) =>
    new BudgetPolicy(
      ledger,
      { ...DEFAULT_CONFIG, ...opts.config, ...config },
      () => `lease-${ledger.leases.size + 1}`,
    );
  let policy = makePolicy();
  let releaseGate: Promise<void> | undefined;
  let acquireGate: Promise<void> | undefined;
  let acquireDelayMs = 0;
  const defaultBudget: BudgetClient = {
    acquire: async (w, t) => {
      await acquireGate;
      const g = policy.acquire(w, t, now);
      now += acquireDelayMs; // 許可の応答の遅れ
      return g;
    },
    heartbeat: async (id) => policy.heartbeat(id, now),
    release: async (id, stoppedAt) => {
      policy.release(id, now, stoppedAt);
    },
  };
  const budget: BudgetClient = opts.budget ?? defaultBudget;
  let releaseFails = false;
  const rawRelease = budget.release.bind(budget);
  budget.release = async (id, stoppedAt) => {
    await releaseGate;
    if (releaseFails) throw new Error("budget release failed");
    await rawRelease(id, stoppedAt);
  };
  let destroyFails = false;
  let destroyDelayMs = 0;
  let lingerAfterDestroy = false;
  let runningLease: string | undefined;
  let delayStopNotice = false;
  const lateNotices: string[] = [];
  let heartbeatGate: Promise<void> | undefined;
  const rawHeartbeat = budget.heartbeat.bind(budget);
  budget.heartbeat = async (id) => {
    await heartbeatGate;
    return rawHeartbeat(id);
  };
  const events: string[] = [];
  const schedules: { at: number; callback: Callback; leaseId: string }[] = [];
  let running = false;
  let runningSince: number | undefined;
  let totalRunningMs = 0;
  let stored: StoredLease | undefined;
  let controller!: WarehouseController;
  const container = {
    running: () => running,
    start: async (maxLifetimeSeconds: number, instanceType: string, leaseId: string, source: string) => {
      runningLease = leaseId;
      events.push(`start ${instanceType}${source === "snapshot" ? " from snapshot" : ""} --max-lifetime ${maxLifetimeSeconds}`);
      if (opts.startFails) throw new Error("no instance");
      if (opts.slowStart) await new Promise((r) => setTimeout(r, 5));
      running = true;
      runningSince = now;
      if (opts.launchThenFail) throw new Error("not ready");
    },
    destroy: async () => {
      events.push("destroy");
      if (destroyFails) throw new Error("destroy failed");
      if (lingerAfterDestroy) return; // 成功応答を返すが、実体はまだ動いている
      if (destroyDelayMs > 0) now += destroyDelayMs; // 停止処理に時間がかかる（時計が進む）
      if (running) {
        if (runningSince !== undefined) totalRunningMs += Math.max(0, now - runningSince);
        running = false;
        runningSince = undefined;
        // 終了の通知（monitor()）は使わない。止めた側（controller）が台帳を閉じる。
        // delayStopNotices() は、古い稼働の stopped() が遅れて呼ばれる場合を作る。
        if (delayStopNotice) lateNotices.push(runningLease!);
      }
    },
  };
  controller = new WarehouseController(
    "WH",
    budget,
    container,
    {
      schedule: async (delaySeconds, callback, leaseId) => {
        schedules.push({ at: now + delaySeconds * 1000, callback, leaseId });
      },
      cancel: async (leaseId) => {
        for (let i = schedules.length - 1; i >= 0; i--) if (schedules[i]!.leaseId === leaseId) schedules.splice(i, 1);
      },
    },
    {
      get: async () => stored,
      put: async (l) => {
        stored = l;
      },
      delete: async () => {
        stored = undefined;
      },
    },
    () => now,
  );
  /** 時計を進め、期限の来た予定（alarm）を実行する。 */
  const advance = async (ms: number) => {
    now += ms;
    for (;;) {
      schedules.sort((a, b) => a.at - b.at);
      const due = schedules[0];
      if (due === undefined || due.at > now) break;
      schedules.shift();
      await controller[due.callback](due.leaseId);
    }
  };
  const crash = () => {
    if (running) {
      if (runningSince !== undefined) totalRunningMs += Math.max(0, now - runningSince);
      running = false;
      runningSince = undefined;
    }
  };
  return {
    controller,
    ledger,
    policy,
    events,
    advance,
    crash,
    isRunning: () => running,
    stored: () => stored,
    pending: () => schedules.map((x) => `${x.callback} ${x.leaseId}`),
    actualSeconds: () => totalRunningMs / 1000,
    budgetStatus: () => policy.status(now),
    /** 変数を変えて再デプロイした場合（台帳は同じで規則だけが変わる）。 */
    recalibrate: (config: Partial<BudgetConfig> = {}) => {
      policy = makePolicy(config);
    },
    setNow: (at: number) => {
      now = at;
    },
    setReleaseFails: (v: boolean) => {
      releaseFails = v;
    },
    setDestroyFails: (v: boolean) => {
      destroyFails = v;
    },
    setDestroyDelay: (ms: number) => {
      destroyDelayMs = ms;
    },
    setLingerAfterDestroy: (v: boolean) => {
      lingerAfterDestroy = v;
    },
    lastStopFailure: () => controller.lastStopFailure(),
    delayStopNotices: () => {
      delayStopNotice = true;
    },
    deliverLateNotices: async () => {
      for (const id of lateNotices.splice(0)) await controller.stopped(id);
    },
    setAcquireDelay: (ms: number) => {
      acquireDelayMs = ms;
    },
    holdAcquire: () => {
      let open!: () => void;
      acquireGate = new Promise((r) => (open = r));
      return () => {
        acquireGate = undefined;
        open();
      };
    },
    holdHeartbeat: () => {
      let open!: () => void;
      heartbeatGate = new Promise((r) => (open = r));
      return () => {
        heartbeatGate = undefined;
        open();
      };
    },
    holdRelease: () => {
      let open!: () => void;
      releaseGate = new Promise((r) => (open = r));
      return () => {
        releaseGate = undefined;
        open();
      };
    },
  };
}

describe("ウェアハウスDOの起動", () => {
  it("Budget DOの許可を得て、--max-lifetime を付けて起動する", async () => {
    const h = harness();
    const r = await h.controller.start("lite");
    expect(r).toMatchObject({ ok: true, alreadyRunning: false });
    expect(h.events).toEqual(["start lite --max-lifetime 1170"]);
    expect(h.isRunning()).toBe(true);
    expect([...h.ledger.leases.values()][0]?.endedAt).toBeNull();
  });

  it("動いていれば、もう一度は起動しない", async () => {
    const h = harness();
    await h.controller.start("lite");
    expect(await h.controller.start("lite")).toMatchObject({ ok: true, alreadyRunning: true });
    expect(h.events).toEqual(["start lite --max-lifetime 1170"]);
  });

  it("動いているときに別のサイズでは起動しない", async () => {
    const h = harness();
    await h.controller.start("lite");
    expect(await h.controller.start("standard-1")).toMatchObject({ ok: false, reason: "size_mismatch" });
  });

  it("スナップショットからの起動も、Budget DOの許可を得てから行う", async () => {
    const h = harness();
    expect(await h.controller.start("lite", "snapshot")).toMatchObject({ ok: true, alreadyRunning: false });
    expect(h.events).toEqual(["start lite from snapshot --max-lifetime 1170"]);
    expect(h.ledger.leases.size).toBe(1);
  });

  it("standard-4 は Budget DOが拒否し、起動しない", async () => {
    const h = harness();
    expect(await h.controller.start("standard-4")).toMatchObject({ ok: false, reason: "instance_type_not_allowed" });
    expect(h.events).toEqual([]);
  });

  it("Budget DOが拒否したら起動しない", async () => {
    const h = harness();
    h.ledger.halted = true;
    expect(await h.controller.start("lite")).toMatchObject({ ok: false, reason: "halted" });
    expect(h.events).toEqual([]);
  });

  it("Budget DOと通信できなければ起動しない（fail closed）", async () => {
    const h = harness({
      budget: {
        acquire: async () => {
          throw new Error("Durable Object reset");
        },
        heartbeat: async () => ({ continue: true }),
        release: async () => {},
      },
    });
    expect(await h.controller.start("lite")).toMatchObject({ ok: false, reason: "ledger_unavailable" });
    expect(h.events).toEqual([]);
  });

  it("起動に失敗したら、台帳の稼働を閉じる", async () => {
    const h = harness({ startFails: true });
    expect(await h.controller.start("lite")).toMatchObject({ ok: false, reason: "start_failed" });
    expect([...h.ledger.leases.values()][0]?.endedAt).toBe(T0);
    expect(h.stored()).toBeUndefined();
  });
});

describe("ウェアハウスDOの停止", () => {
  it("連続稼働の上限（15分）で alarm から destroy() し、台帳に停止を書く", async () => {
    const h = harness();
    await h.controller.start("lite");
    await h.advance(14 * 60_000);
    expect(h.isRunning()).toBe(true);
    await h.advance(60_000);
    expect(h.isRunning()).toBe(false);
    expect(h.events.at(-1)).toBe("destroy");
    expect([...h.ledger.leases.values()][0]?.endedAt).toBe(T0 + 15 * 60_000);
    expect(h.stored()).toBeUndefined();
  });

  it("停止スイッチが入ったら、次の報告（既定90秒以内）で destroy() する", async () => {
    const h = harness();
    await h.controller.start("lite");
    h.ledger.halted = true;
    await h.advance(HEARTBEAT_SECONDS * 1000);
    expect(h.isRunning()).toBe(false);
  });

  it("Budget DOと通信できなくなったら、走っている稼働を destroy() する（fail closed）", async () => {
    const h = harness();
    await h.controller.start("lite");
    let broken = false;
    const original = h.policy.heartbeat.bind(h.policy);
    h.policy.heartbeat = (id, now) => {
      if (broken) throw new Error("unreachable");
      return original(id, now);
    };
    await h.advance(HEARTBEAT_SECONDS * 1000);
    expect(h.isRunning()).toBe(true);
    broken = true;
    await h.advance(HEARTBEAT_SECONDS * 1000);
    expect(h.isRunning()).toBe(false);
  });

  it("Containerが自分で止まっていたら（アイドル停止・寿命）、次の報告で台帳に停止を書く", async () => {
    const h = harness();
    await h.controller.start("lite");
    h.crash();
    await h.advance(HEARTBEAT_SECONDS * 1000);
    expect([...h.ledger.leases.values()][0]?.endedAt).toBe(T0 + HEARTBEAT_SECONDS * 1000);
    expect(h.stored()).toBeUndefined();
  });

  it("停止の要求で destroy() し、台帳の稼働を閉じる", async () => {
    const h = harness();
    await h.controller.start("lite");
    await h.controller.stop();
    expect(h.isRunning()).toBe(false);
    expect([...h.ledger.leases.values()][0]?.endedAt).not.toBeNull();
    expect(h.stored()).toBeUndefined();
  });

  it("止めた稼働の予定（報告・連続稼働の上限）は消し、次の稼働のアイドル停止を遅らせない", async () => {
    const h = harness();
    await h.controller.start("lite");
    const first = h.stored()!.id;
    await h.advance(50_000);
    await h.controller.stop();
    await h.controller.start("lite");
    const second = h.stored()!.id;
    expect(h.pending().some((p) => p.endsWith(first))).toBe(false);
    expect(h.pending().filter((p) => p.endsWith(second))).toHaveLength(2);
  });

  it("自分で止まった稼働の後に起動するときは、前の稼働を閉じ、その予定を消す", async () => {
    const h = harness();
    await h.controller.start("lite");
    const first = h.stored()!.id;
    await h.advance(60_000);
    h.crash(); // アイドル停止（報告はまだ来ていない）
    await h.advance(10_000);
    await h.controller.start("lite");
    expect(h.ledger.leases.get(first)?.endedAt).not.toBeNull();
    expect(h.pending().some((p) => p.endsWith(first))).toBe(false);
  });

  it("古い稼働の alarm は、新しい稼働を止めない", async () => {
    const h = harness();
    await h.controller.start("lite");
    await h.controller.stop();
    await h.advance(60_000);
    await h.controller.start("lite");
    // 最初の稼働の上限（T0+15分）が来ても、2回目（T0+1分に開始）はまだ動く
    await h.advance(14 * 60_000 + 1);
    expect(h.isRunning()).toBe(true);
    await h.advance(60_000);
    expect(h.isRunning()).toBe(false);
  });

  it("前の稼働の停止の後始末が、release を待つ間に始まった新しい稼働を消さない", async () => {
    const h = harness();
    await h.controller.start("lite");
    const resume = h.holdRelease();
    h.crash();
    const cleanup = h.controller.stopped(h.stored()!.id); // 報告が止まったのに気づいた。release で止まっている
    await h.advance(1000);
    // 新しい起動は、前の稼働を閉じてから許可を得る（release を待つ）
    const starting = h.controller.start("lite");
    resume();
    const r = await starting;
    expect(r.ok).toBe(true);
    await cleanup;
    expect(h.stored()?.id).toBe(r.ok ? r.lease.id : "");
    // 新しい稼働は、引き続き連続稼働の上限で止まる
    await h.advance(15 * 60_000);
    expect(h.isRunning()).toBe(false);
  });

  it("起動の失敗の後始末で destroy() に失敗したら、稼働を残して止め直す", async () => {
    const h = harness({ launchThenFail: true });
    h.setDestroyFails(true);
    expect(await h.controller.start("lite")).toMatchObject({ ok: false, reason: "start_failed" });
    expect(h.isRunning()).toBe(true);
    expect(h.stored()).toBeDefined();
    expect([...h.ledger.leases.values()][0]?.endedAt).toBeNull();
    // 別のウェアハウスは、まだ同時稼働の上限で拒否される
    expect(h.policy.acquire("OTHER", "lite", T0)).toMatchObject({ ok: false, reason: "concurrency_limit" });
    h.setDestroyFails(false);
    await h.advance(30_000);
    expect(h.isRunning()).toBe(false);
    expect(h.stored()).toBeUndefined();
    expect([...h.ledger.leases.values()][0]?.endedAt).toBe(T0 + 30_000);
  });

  it("同じウェアハウスへの同時の起動は1つずつ処理し、2つ目は動いている稼働を返す", async () => {
    const h = harness({ slowStart: true });
    const [a, b] = await Promise.all([h.controller.start("lite"), h.controller.start("lite")]);
    expect(a).toMatchObject({ ok: true, alreadyRunning: false });
    expect(b).toMatchObject({ ok: true, alreadyRunning: true });
    expect(h.events.filter((e) => e.startsWith("start"))).toHaveLength(1);
    expect(h.ledger.leases.size).toBe(1);
    // 保存した稼働は台帳で開いている稼働で、報告で止められない
    expect(h.ledger.get(h.stored()!.id)?.endedAt).toBeNull();
    await h.advance(HEARTBEAT_SECONDS * 1000);
    expect(h.isRunning()).toBe(true);
  });

  it("古い稼働への報告の応答が、待つ間に始まった新しい稼働を止めない", async () => {
    const h = harness();
    await h.controller.start("lite");
    const old = h.stored()!.id;
    h.ledger.halted = true; // 古い稼働への応答は「止めよ」になる
    const resume = h.holdHeartbeat();
    const pending = h.controller.heartbeat(old);
    await new Promise((r) => setTimeout(r, 0)); // 報告が Budget DO への RPC で待っている
    await h.controller.stop();
    h.ledger.halted = false;
    const r = await h.controller.start("lite");
    expect(r.ok).toBe(true);
    h.ledger.halted = true;
    resume();
    expect(await pending).toBe(false);
    expect(h.isRunning()).toBe(true);
    expect(h.stored()?.id).not.toBe(old);
  });

  it("起動が許可を待つ間に来た停止は、その起動の後に止める", async () => {
    const h = harness();
    const resume = h.holdAcquire();
    const starting = h.controller.start("lite");
    let stopped = false;
    const stopping = h.controller.stop().then(() => {
      stopped = true;
    });
    await new Promise((r) => setTimeout(r, 0));
    expect(stopped).toBe(false); // 停止は起動を待つ
    resume();
    expect(await starting).toMatchObject({ ok: true });
    await stopping;
    expect(h.isRunning()).toBe(false);
    expect(h.stored()).toBeUndefined();
    expect([...h.ledger.leases.values()][0]?.endedAt).not.toBeNull();
  });

  it("エンジンの寿命は、許可の時刻から数えた expiresAt までの残り（余裕を引く）にする", async () => {
    const h = harness();
    h.setAcquireDelay(10_000);
    const r = await h.controller.start("lite");
    expect(r.ok).toBe(true);
    // 20分 − 応答の遅れ10秒 − 余裕30秒
    expect(h.events).toEqual(["start lite --max-lifetime 1160"]);
    if (!r.ok) return;
    // エンジンは台帳の expiresAt より前に終わる
    expect(T0 + 10_000 + 1160 * 1000).toBeLessThan(r.lease.expiresAt);
  });

  it("寿命がほとんど残っていない許可では起動せず、台帳の稼働を閉じる", async () => {
    const h = harness();
    h.setAcquireDelay(19 * 60_000);
    expect(await h.controller.start("lite")).toMatchObject({ ok: false, reason: "start_failed" });
    expect(h.events).toEqual([]);
    expect([...h.ledger.leases.values()][0]?.endedAt).not.toBeNull();
    expect(h.stored()).toBeUndefined();
  });

  it("通常停止で実体の稼働時間とBudgetの秒数が一致し、稼働が閉じる", async () => {
    const h = harness();
    await h.controller.start("lite");
    const id = h.stored()!.id;
    await h.advance(300_000);
    await h.controller.stop();
    expect(h.isRunning()).toBe(false);
    expect(h.actualSeconds()).toBe(300);
    expect(h.budgetStatus().usedSeconds).toBe(300);
    expect(h.budgetStatus().active).toEqual([]);
    expect(h.ledger.get(id)?.endedAt).toBe(T0 + 300_000);
    expect(h.stored()).toBeUndefined();
  });

  it("停止の知らせが遅れて届いても、実際に止まった時刻でBudgetの秒数を閉じる", async () => {
    const h = harness();
    await h.controller.start("lite");
    const id = h.stored()!.id;
    // 実体は T0+120s に止まったが、通知は T0+200s に届いた。
    h.setNow(T0 + 200_000);
    expect(await h.controller.stopped(id, T0 + 120_000)).toBe(true);
    expect(h.ledger.get(id)?.endedAt).toBe(T0 + 120_000);
    expect(h.budgetStatus().usedSeconds).toBe(120);
    expect(h.stored()).toBeUndefined();
    // 同じ通知がもう一度届いても二重に閉じない。
    h.setNow(T0 + 300_000);
    expect(await h.controller.stopped(id, T0 + 120_000)).toBe(true);
    expect(h.ledger.get(id)?.endedAt).toBe(T0 + 120_000);
    expect(h.budgetStatus().usedSeconds).toBe(120);
  });

  it("異常終了は次の報告で検知して閉じ、再起動できる（検知までの遅れは多めに数える）", async () => {
    const h = harness();
    await h.controller.start("lite");
    const first = h.stored()!.id;
    await h.advance(45_000);
    h.crash(); // T0+45s で実体が自分で止まった
    await h.advance(45_000); // T0+90s の報告で気づく
    expect(h.isRunning()).toBe(false);
    expect(h.actualSeconds()).toBe(45);
    expect(h.ledger.get(first)?.endedAt).toBe(T0 + HEARTBEAT_SECONDS * 1000);
    expect(h.budgetStatus().usedSeconds).toBe(HEARTBEAT_SECONDS);
    expect(h.budgetStatus().usedSeconds - h.actualSeconds()).toBeLessThanOrEqual(HEARTBEAT_SECONDS);
    expect(h.stored()).toBeUndefined();
    const again = await h.controller.start("lite");
    expect(again).toMatchObject({ ok: true, alreadyRunning: false });
    if (!again.ok) return;
    expect(again.lease.id).not.toBe(first);
    expect(h.ledger.get(first)?.endedAt).toBe(T0 + HEARTBEAT_SECONDS * 1000);
    expect(h.ledger.get(again.lease.id)?.endedAt).toBeNull();
  });

  it("停止に失敗したら実体と台帳を残して検知し、再試行で止めて実際の秒数に合わせる", async () => {
    const h = harness();
    await h.controller.start("lite");
    const id = h.stored()!.id;
    await h.advance(10_000);
    h.setDestroyFails(true);
    await expect(h.controller.stop()).rejects.toThrow("could not be stopped");
    expect(h.isRunning()).toBe(true);
    expect(h.stored()?.id).toBe(id);
    expect(h.ledger.get(id)?.endedAt).toBeNull();
    expect(h.controller.lastStopFailure()).toMatchObject({ phase: "destroy", leaseId: id, retries: 1 });
    expect(h.pending()).toContain(`enforceMaxRun ${id}`);
    // 1回目の再試行も失敗しても、稼働を残したまま再試行を続ける。
    await h.advance(30_000);
    expect(h.isRunning()).toBe(true);
    expect(h.ledger.get(id)?.endedAt).toBeNull();
    expect(h.controller.lastStopFailure()).toMatchObject({ phase: "destroy", leaseId: id, retries: 2 });
    h.setDestroyFails(false);
    await h.advance(30_000);
    expect(h.isRunning()).toBe(false);
    expect(h.ledger.get(id)?.endedAt).toBe(T0 + 70_000);
    expect(h.actualSeconds()).toBe(70);
    expect(h.budgetStatus().usedSeconds).toBe(70);
    expect(h.controller.lastStopFailure()).toBeNull();
    expect(h.stored()).toBeUndefined();
  });

  it("destroy() の応答が遅いときは完了後に止まったことを確認した時刻で台帳を閉じる", async () => {
    const h = harness();
    await h.controller.start("lite");
    const id = h.stored()!.id;
    await h.advance(10_000);
    h.setDestroyDelay(5_000);
    await h.controller.stop();
    expect(h.isRunning()).toBe(false);
    expect(h.actualSeconds()).toBe(15);
    expect(h.budgetStatus().usedSeconds).toBe(15);
    expect(h.ledger.get(id)?.endedAt).toBe(T0 + 15_000);
    expect(h.stored()).toBeUndefined();
  });

  it("destroy() の成功応答の後も稼働していれば台帳を閉じず、alarmの再試行で止める", async () => {
    const h = harness();
    await h.controller.start("lite");
    const id = h.stored()!.id;
    await h.advance(10_000);
    h.setLingerAfterDestroy(true);
    await expect(h.controller.stop()).rejects.toThrow("could not be stopped");
    expect(h.isRunning()).toBe(true);
    expect(h.stored()?.id).toBe(id);
    expect(h.ledger.get(id)?.endedAt).toBeNull();
    expect(h.lastStopFailure()).toMatchObject({ phase: "destroy", leaseId: id, retries: 1 });
    expect(h.pending()).toContain(`enforceMaxRun ${id}`);
    // まだ動いているので同時稼働の枠も返さない。
    expect(h.policy.acquire("OTHER", "lite", T0 + 10_000)).toMatchObject({ ok: false, reason: "concurrency_limit" });
    h.setLingerAfterDestroy(false);
    await h.advance(30_000);
    expect(h.isRunning()).toBe(false);
    expect(h.actualSeconds()).toBe(40);
    expect(h.budgetStatus().usedSeconds).toBe(40);
    expect(h.ledger.get(id)?.endedAt).toBe(T0 + 40_000);
    expect(h.lastStopFailure()).toBeNull();
    expect(h.stored()).toBeUndefined();
  });

  it("停止を台帳に書けなければ停止時刻を残して再試行し、遅れて書けても実際の秒数で閉じる", async () => {
    const h = harness();
    await h.controller.start("lite");
    const id = h.stored()!.id;
    await h.advance(10_000);
    h.setReleaseFails(true);
    await expect(h.controller.stop()).rejects.toThrow("could not be stopped");
    expect(h.isRunning()).toBe(false);
    expect(h.stored()?.stoppedAt).toBe(T0 + 10_000);
    expect(h.ledger.get(id)?.endedAt).toBeNull();
    expect(h.controller.lastStopFailure()).toMatchObject({ phase: "release", leaseId: id });
    expect(h.pending()).toContain(`enforceMaxRun ${id}`);
    h.setReleaseFails(false);
    await h.advance(30_000);
    expect(h.ledger.get(id)?.endedAt).toBe(T0 + 10_000);
    expect(h.actualSeconds()).toBe(10);
    expect(h.budgetStatus().usedSeconds).toBe(10);
    expect(h.controller.lastStopFailure()).toBeNull();
    expect(h.stored()).toBeUndefined();
  });

  it("予算到達で停止に失敗しても再試行して止め、実際の秒数で閉じて翌月は再起動できる", async () => {
    const h = harness();
    await h.controller.start("lite");
    const first = h.stored()!.id;
    await h.advance(50_000);
    // 変数を変えて再デプロイした（同じ台帳に厳しい予算）。
    h.recalibrate({ freeFraction: 0, overageUsd: 0 });
    h.setDestroyFails(true);
    await h.advance(40_000); // T0+90s の報告で monthly_budget
    expect(h.isRunning()).toBe(true);
    expect(h.ledger.get(first)?.endedAt).toBeNull();
    expect(h.controller.lastStopFailure()).toMatchObject({ phase: "destroy", leaseId: first });
    h.setDestroyFails(false);
    await h.advance(30_000); // T0+120s の再試行で停止
    expect(h.isRunning()).toBe(false);
    expect(h.ledger.get(first)?.endedAt).toBe(T0 + 120_000);
    expect(h.actualSeconds()).toBe(120);
    expect(h.budgetStatus().usedSeconds).toBe(120);
    expect(h.controller.lastStopFailure()).toBeNull();
    expect(h.stored()).toBeUndefined();
    // 同じ月は予算で拒否する。
    expect(await h.controller.start("lite")).toMatchObject({ ok: false, reason: "monthly_budget" });
    // 翌月は再び許可される（月の台帳が新しくなる）。
    h.setNow(Date.UTC(2027, 0, 1, 0, 0, 1));
    h.recalibrate();
    const next = await h.controller.start("lite");
    expect(next).toMatchObject({ ok: true, alreadyRunning: false });
    if (!next.ok) return;
    expect(next.lease.id).not.toBe(first);
    expect(h.budgetStatus().active.map((l) => l.id)).toEqual([next.lease.id]);
  });

  it("前の稼働の終了の通知が次の起動の後に届いても、新しい稼働を閉じない", async () => {
    const h = harness();
    await h.controller.start("lite");
    const old = h.stored()!.id;
    h.delayStopNotices();
    await h.controller.stop(); // 通知はまだ届かない
    const r = await h.controller.start("lite");
    expect(r.ok).toBe(true);
    const fresh = h.stored()!.id;
    await h.deliverLateNotices();
    expect(h.ledger.get(old)?.endedAt).not.toBeNull();
    expect(h.ledger.get(fresh)?.endedAt).toBeNull();
    expect(h.stored()?.id).toBe(fresh);
    // 新しい稼働は、引き続き連続稼働の上限で止まる
    await h.advance(15 * 60_000);
    expect(h.isRunning()).toBe(false);
  });
});
