// ネイティブ版のエンジンサーバー（crates/server）にHTTPで送る（段階0の計画09）。
//
// ネイティブ版のエッジ（Node）は、いつもこれを使う。Workers版のエッジは、開発用に `ENGINE_URL` を与えたときだけ
// これを使う（ContainerのDOを通らずに、手元のネイティブ版のエンジンにつなぐ。両ターゲットに同じ契約テストを流すため）。
// エンジンは常に動いているプロセスなので、起動の代わりに生存確認だけをする。
import type { PendingTable, WarehouseRequest } from "../core/types";
import { edgeError } from "../core/wasm";
import type { EnginePort } from "../warehouse/gate";

export class HttpEngine implements EnginePort {
  constructor(
    private readonly baseUrl: string,
    // 包んで呼ぶ（workerdでは、グローバルの fetch を別のオブジェクトのメソッドとして呼ぶと Illegal invocation になる）。
    private readonly fetchImpl: typeof fetch = (input, init) => fetch(input, init),
  ) {}

  private url(path: string): string {
    return new URL(path, this.baseUrl.endsWith("/") ? this.baseUrl : `${this.baseUrl}/`).toString();
  }

  async ensureRunning(): Promise<void> {
    let ok = false;
    try {
      ok = (await this.fetchImpl(this.url("healthz"))).ok;
    } catch {
      ok = false;
    }
    if (!ok) throw edgeError("WAREHOUSE_SUSPENDED", `the engine at ${this.baseUrl} is not reachable`);
  }

  execute(request: WarehouseRequest): Promise<Response> {
    return this.fetchImpl(this.url("v1/statements"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(request),
    });
  }

  /** CREATE TABLE のIceberg側の作成（POST /v1/tables）。 */
  async createTable(pending: PendingTable): Promise<void> {
    const res = await this.fetchImpl(this.url("v1/tables"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        namespace: pending.namespace,
        table: pending.physical,
        columns: pending.columns,
        operation_id: pending.operation,
        child_id: 0,
      }),
    });
    if (!res.ok) throw edgeError("INTERNAL_ERROR", `the engine could not create the table: ${await res.text()}`);
  }
}
