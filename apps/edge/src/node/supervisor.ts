// ネイティブ版で常駐する補助プロセス（Task・GC）の監督（段階3の3A-06）。
//
// 子が異常終了したら検知して再起動する。前の子が完全に終わるまで次の子を起動せず、tick も一度に
// 1つずつ処理する。再開後の予定・回収は台帳からやり直すので、同じ処理を重ねない。
import { type ChildProcess, type ChildProcessByStdio, spawn } from "node:child_process";
import { createInterface } from "node:readline";
import type { Readable, Writable } from "node:stream";

export interface WorkerProcess {
  child: ChildProcessByStdio<Writable, Readable, null>;
  /** 子の標準出力の行。 */
  lines: AsyncIterator<string>;
}

export interface RestartOptions {
  /** 異常終了から再起動までの最初の待ち（ミリ秒）。 */
  restartDelayMs?: number;
  /** 続けて終了したときの待ちの上限（ミリ秒）。 */
  maxRestartDelayMs?: number;
}

export interface SupervisorOptions extends RestartOptions {
  /** ログのイベント名とコマンド引数に使う名前。 */
  name: "gc" | "task";
  command: string;
  args: string[];
  env: NodeJS.ProcessEnv;
  /** 1つの tick を処理する。失敗しても投げず、その tick の中だけで扱う。 */
  onTick(worker: WorkerProcess): Promise<void>;
}

const DEFAULT_RESTART_DELAY_MS = 100;
const MAX_RESTART_DELAY_MS = 5_000;

export function startWorkerSupervisor(options: SupervisorOptions): () => void {
  const { name } = options;
  let stopped = false;
  let current: ChildProcess | undefined;
  let timer: NodeJS.Timeout | undefined;
  let wake: (() => void) | undefined;
  const baseDelay = options.restartDelayMs ?? DEFAULT_RESTART_DELAY_MS;
  const maxDelay = options.maxRestartDelayMs ?? MAX_RESTART_DELAY_MS;
  let delay = baseDelay;

  const sleep = (ms: number) =>
    new Promise<void>((resolve) => {
      wake = resolve;
      timer = setTimeout(() => {
        timer = undefined;
        wake = undefined;
        resolve();
      }, ms);
    });

  const run = async () => {
    while (!stopped) {
      const child: ChildProcessByStdio<Writable, Readable, null> = spawn(options.command, options.args, {
        env: options.env,
        stdio: ["pipe", "pipe", "inherit"],
      });
      current = child;
      const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
      let spawnError: Error | undefined;
      const closed = new Promise<{ code: number | null; signal: NodeJS.Signals | null }>((resolve) => {
        child.once("error", (error) => {
          spawnError = error;
          if (!stopped) console.warn(name === "gc" ? "GC worker unavailable" : "Task worker unavailable");
        });
        child.once("close", (code, signal) => {
          if (!stopped) {
            console.warn(
              JSON.stringify({
                event: `${name}_worker_exited`,
                code,
                signal,
                ...(spawnError === undefined ? {} : { error: spawnError.message }),
                restarting: true,
              }),
            );
          }
          resolve({ code, signal });
        });
      });
      child.stdin.on("error", () => child.kill());
      const worker: WorkerProcess = { child, lines };
      try {
        for (;;) {
          const next = await lines.next();
          if (next.done) break;
          if (next.value !== "tick") {
            throw new Error(name === "gc" ? "Invalid GC tick" : "Invalid task tick");
          }
          await options.onTick(worker);
          if (stopped) break;
          if (child.stdin.destroyed || child.exitCode !== null || child.signalCode !== null) break;
          child.stdin.write("done\n");
          delay = baseDelay;
        }
      } catch (error) {
        if (!stopped) {
          console.warn(JSON.stringify({ event: `${name}_worker_failed`, error: String(error) }));
        }
      }
      if (!stopped && child.exitCode === null && child.signalCode === null) child.kill();
      await closed;
      if (current === child) current = undefined;
      if (stopped) break;
      await sleep(delay);
      delay = Math.min(delay * 2, maxDelay);
    }
  };
  void run().catch((error) => {
    if (!stopped) {
      console.warn(JSON.stringify({ event: `${name}_worker_supervisor_failed`, error: String(error) }));
    }
  });
  return () => {
    if (stopped) return;
    stopped = true;
    if (timer !== undefined) {
      clearTimeout(timer);
      timer = undefined;
    }
    wake?.();
    wake = undefined;
    const child = current;
    if (child !== undefined) {
      current = undefined;
      if (child.exitCode === null && child.signalCode === null) child.kill();
    }
  };
}
