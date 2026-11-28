// wrangler dev から空のContainerを起動できるかを確かめる最小のWorker（段階0の計画01）。
import { Container, getContainer } from "@cloudflare/containers";

export class SmokeContainer extends Container {
  defaultPort = 8080;
  sleepAfter = "1m";
}

interface Env {
  SMOKE: DurableObjectNamespace<SmokeContainer>;
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    return getContainer(env.SMOKE).fetch(request);
  },
};
