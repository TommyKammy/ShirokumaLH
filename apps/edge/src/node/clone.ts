import { spawn } from "node:child_process";
import type { CloneTransport } from "../account/clone";

// One private metadata request, independent of the warehouse process pool.
export function cloneProcess(command: string, env: NodeJS.ProcessEnv): CloneTransport {
  return (step) =>
    new Promise((resolve, reject) => {
      const child = spawn(command, ["--clone"], { env, stdio: ["pipe", "pipe", "inherit"], timeout: 60000 });
      let response = "";
      child.on("error", reject);
      child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
        response += chunk;
      });
      child.stdin.on("error", reject);
      child.on("close", (code) => {
        if (code !== 0) return reject(Error("Catalog unavailable"));
        try {
          resolve(JSON.parse(response));
        } catch (e) {
          reject(e);
        }
      });
      child.stdin.end(JSON.stringify(step));
    });
}
