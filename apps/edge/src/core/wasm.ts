// core.wasm（crates/adapters/cloudflare）の呼び出し。JSONの要求を渡し、JSONの応答を受け取る。
// インスタンスは1つのアカウントの状態（正本か写し）を持つ。DOはインスタンスを自分で作り、捨てるときは作り直す。
// wasmが落ちた（trap）インスタンスは状態が壊れているかもしれないので、呼び出し側で捨てる（CoreTrap）。
import type { CoreError, CoreReply, CoreRequest, SessionInfo } from "./types";

/** 監査の受付時点の利用者と主ロール。実際に認可するセッションと照合する。 */
export interface StatementActor {
  userId: string;
  role: string;
}

export function checkActor(info: SessionInfo, actor: StatementActor): void {
  if (actor.userId !== info.user_id || actor.role !== (info.role ?? "")) {
    throw edgeError("AUTHORIZATION_UNAVAILABLE", "The session actor changed before execution.");
  }
}

interface CoreExports {
  memory: WebAssembly.Memory;
  shirokuma_alloc(len: number): number;
  shirokuma_free(ptr: number, len: number): void;
  shirokuma_call(ptr: number, len: number): bigint;
}

/** wasmが落ちた。このインスタンスはもう使わない。 */
export class CoreTrap extends Error {
  constructor(cause: unknown) {
    super(`core.wasm trapped: ${String(cause)}`);
    this.name = "CoreTrap";
  }
}

/** コアが返したエラー（仕様書 §10.3）。 */
export class CoreFailure extends Error {
  readonly code: string;
  readonly sqlstate: string;
  readonly status: number;
  constructor(e: CoreError) {
    super(e.message);
    this.name = "CoreFailure";
    this.code = e.code;
    this.sqlstate = e.sqlstate;
    this.status = e.status;
  }
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

export class CoreWasm {
  private readonly exports: CoreExports;
  private broken = false;

  constructor(module: WebAssembly.Module) {
    const instance = new WebAssembly.Instance(module, {});
    this.exports = instance.exports as unknown as CoreExports;
  }

  /** wasmが落ちたことがあるか（落ちたインスタンスは作り直す）。 */
  get isBroken(): boolean {
    return this.broken;
  }

  /** 要求を1つ処理する。コアのエラーは CoreFailure、wasmの異常は CoreTrap。 */
  call<R extends CoreRequest>(request: R): CoreReply<R> {
    if (this.broken) throw new CoreTrap("the instance trapped earlier");
    const e = this.exports;
    let text: string;
    try {
      const body = encoder.encode(JSON.stringify(request));
      const ptr = e.shirokuma_alloc(body.length);
      new Uint8Array(e.memory.buffer, ptr, body.length).set(body);
      const packed = BigInt.asUintN(64, e.shirokuma_call(ptr, body.length));
      const outPtr = Number(packed >> 32n);
      const outLen = Number(packed & 0xffff_ffffn);
      text = decoder.decode(new Uint8Array(e.memory.buffer, outPtr, outLen));
      e.shirokuma_free(outPtr, outLen);
    } catch (err) {
      this.broken = true;
      throw new CoreTrap(err);
    }
    const parsed = JSON.parse(text) as { ok?: unknown; error?: CoreError };
    if (parsed.error !== undefined) throw new CoreFailure(parsed.error);
    return parsed.ok as CoreReply<R>;
  }
}

/** 128ビットの乱数（32桁の16進）。記録の種と操作IDに使う。 */
export function random128(): string {
  const b = new Uint8Array(16);
  crypto.getRandomValues(b);
  return [...b].map((x) => x.toString(16).padStart(2, "0")).join("");
}

/** UUIDv7（時刻順の操作ID。エンジンの証跡に入る）。 */
export function uuid7(now = Date.now()): string {
  const b = new Uint8Array(16);
  crypto.getRandomValues(b);
  let t = now;
  for (let i = 5; i >= 0; i--) {
    b[i] = t & 0xff;
    t = Math.floor(t / 256);
  }
  b[6] = (b[6]! & 0x0f) | 0x70;
  b[8] = (b[8]! & 0x3f) | 0x80;
  const h = [...b].map((x) => x.toString(16).padStart(2, "0")).join("");
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
}

/** エッジ（TS）で作るエラー。SQLSTATEとHTTPステータスは crates/core と crates/contracts の対応と同じにする。 */
const EDGE_ERRORS = {
  INSUFFICIENT_PRIVILEGES: { sqlstate: "42501", status: 403 },
  STALE_TABLE_SELECTION: { sqlstate: "40001", status: 412 },
  COMMIT_CONFLICT: { sqlstate: "40001", status: 409 },
  CATALOG_VERSION_CHANGED: { sqlstate: "40001", status: 409 },
  AUTHORIZATION_UNAVAILABLE: { sqlstate: "08006", status: 503 },
  NO_CURRENT_WAREHOUSE: { sqlstate: "57P03", status: 400 },
  OPERATION_OUTCOME_UNKNOWN: { sqlstate: "40003", status: 500 },
  WAREHOUSE_SUSPENDED: { sqlstate: "57P03", status: 503 },
  WAREHOUSE_SIZE_NOT_AVAILABLE: { sqlstate: "0A000", status: 501 },
  SYNTAX_ERROR: { sqlstate: "42000", status: 400 },
  INVALID_PARAMETER_VALUE: { sqlstate: "22023", status: 400 },
  FEATURE_NOT_SUPPORTED: { sqlstate: "0A000", status: 501 },
  OBJECT_NOT_FOUND: { sqlstate: "42S02", status: 404 },
  OBJECT_ALREADY_EXISTS: { sqlstate: "42710", status: 409 },
  INTERNAL_ERROR: { sqlstate: "XX000", status: 500 },
  STATEMENT_TIMEOUT: { sqlstate: "57014", status: 504 },
  QUEUE_TIMEOUT: { sqlstate: "57014", status: 504 },
  QUERY_CANCELLED: { sqlstate: "57014", status: 499 },
  RESOURCE_LIMIT_EXCEEDED: { sqlstate: "53000", status: 429 },
  SEQUENCE_EXHAUSTED: { sqlstate: "2200H", status: 400 },
  AI_UNAVAILABLE: { sqlstate: "08006", status: 503 },
  AI_DATA_SCOPE_VIOLATION: { sqlstate: "42501", status: 403 },
  AI_RESPONSE_INVALID: { sqlstate: "22000", status: 502 },
} as const;

export function edgeError(code: keyof typeof EDGE_ERRORS, message: string): CoreFailure {
  return new CoreFailure({ code, message, ...EDGE_ERRORS[code] });
}

/** コア・アダプターのコードを、既知の対応表のエラーにする（未知は fallback）。 */
export function codedFailure(code: string, message: string, fallback = "INTERNAL_ERROR"): CoreFailure {
  const key = (Object.hasOwn(EDGE_ERRORS, code) ? code : fallback) as keyof typeof EDGE_ERRORS;
  return new CoreFailure({ code: key, message, ...EDGE_ERRORS[key] });
}

/** 応答の本文（仕様書 §10.3）。 */
export function errorBody(e: unknown): { status: number; body: { code: string; sqlstate: string; message: string } } {
  const f = e instanceof CoreFailure ? e : edgeError("INTERNAL_ERROR", e instanceof Error ? e.message : String(e));
  return { status: f.status, body: { code: f.code, sqlstate: f.sqlstate, message: f.message } };
}
