// 管理用の内部入口（ADR-0003、3B-01）。
//
// 通常の default export の fetch は公開の制御 API 用で、/gc は受け付けない。
// この名前付き WorkerEntrypoint だけを、エッジの GC_SERVICE サービスバインディング
// （entrypoint: "MaintenanceEntrypoint"）から呼ぶ。
import { WorkerEntrypoint } from "cloudflare:workers";
import type { Env } from "./env";
import { handleMaintenanceRequest } from "./maintenance";

export class MaintenanceEntrypoint extends WorkerEntrypoint<Env> {
  override fetch(request: Request): Promise<Response> {
    return handleMaintenanceRequest(request, this.env);
  }
}
