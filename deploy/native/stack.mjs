#!/usr/bin/env node
// 管理者の端末で実行。Compose のプロジェクトは作成時に払い出し、復元時も再利用しない。
import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import {
  realpathSync,
  existsSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
  rmdirSync,
  statSync,
  unlinkSync,
} from "node:fs";
import { basename, dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

process.umask(0o077);
const [action, folder, ...args] = process.argv.slice(2);
if (!folder) throw Error("stack.mjs init|up|stop|status|backup|restore DIR [arguments]");
const target = resolve(folder);
const home = existsSync(target) ? realpathSync(target) : resolve(realpathSync(dirname(target)), basename(target));
const here = fileURLToPath(new URL(".", import.meta.url));
const file = home + "/config.json";
const id = home + "/project";
const secret = (n = 32) => randomBytes(n).toString("hex");
const project = () => writeFileSync(id, "lh-" + secret(10), { flag: "wx" });
function init() {
  const config = {
    LH_ACCESS: secret(10),
    LH_SECRET: secret(),
    LH_KEY: secret(16),
    LH_PG: secret(),
    BETTER_AUTH_SECRET: secret(),
    LH_PORT: process.env.LH_PORT || "8798",
  };
  for (const key of ["PUBLIC_URL", "OIDC_ISSUER", "OIDC_CLIENT_ID", "FIRST_ADMIN_SUBJECT"]) {
    if (!process.env[key]?.trim()) throw Error("missing " + key);
    config[key] = process.env[key];
  }
  for (const key of ["PUBLIC_URL", "OIDC_ISSUER"]) {
    const url = new URL(config[key]);
    if (
      url.username ||
      url.password ||
      url.search ||
      url.hash ||
      !(
        url.protocol === "https:" ||
        (url.protocol === "http:" && ["localhost", "127.0.0.1"].includes(url.hostname))
      ) ||
      (key === "PUBLIC_URL" && config[key] !== url.origin)
    )
      throw Error("invalid " + key);
  }
  for (const key of ["OIDC_CLIENT_SECRET", "MAX_RUNNING_INSTANCES", "DAILY_RUN_SECONDS", "STORAGE_LIMIT_BYTES", "LH_GC_ENABLED"]) {
    if (process.env[key]) config[key] = process.env[key];
  }
  mkdirSync(home);
  writeFileSync(file, JSON.stringify(config, null, 2), { flag: "wx" });
  project();
  writeFileSync(home + "/NEW", "");
}

function run(cmd, argv, options = {}) {
  const result = spawnSync(cmd, argv, { stdio: "inherit", ...options });
  if (result.status !== 0)
    throw Error(cmd + " failed (" + (result.status ?? result.error?.code ?? result.signal) + ")");
  return result.stdout?.toString().trim();
}

if (action === "init") init();
else if (action === "restore") {
  mkdirSync(home);
  project();
} else if (statSync(home).mode & 0o077) throw Error("private instance directory required (0700)");
const name = readFileSync(id, "utf8");
if (!/^lh-[0-9a-f]{20}$/.test(name)) throw Error("invalid instance id");
const image = process.env.LH_IMAGE || "shirokumalh-native:local";
const blocked = home + "/RESTORING";
if (action === "restore") writeFileSync(blocked, "offline");
else if (existsSync(blocked)) throw Error("restore incomplete");
function compose(...params) {
  const c = JSON.parse(readFileSync(file, "utf8"));
  if (!/^[1-9]\d{0,4}$/.test(c.LH_PORT) || +c.LH_PORT > 65535) throw Error("invalid LH_PORT");
  if (params[0] === "up" || params[0] === "create") {
    const s3 = {
      identities: [
        {
          name: "lake",
          credentials: [{ accessKey: c.LH_ACCESS, secretKey: c.LH_SECRET }],
          actions: ["Admin", "Read", "List", "Tagging", "Write"],
        },
      ],
    };
    writeFileSync(home + "/s3.json", JSON.stringify(s3));
  }
  run("docker", ["compose", "--env-file", "/dev/null", "-f", here + "stack.yaml", "-p", name, ...params], {
    env: {
      ...process.env,
      OIDC_CLIENT_SECRET: "",
      MAX_RUNNING_INSTANCES: "",
      DAILY_RUN_SECONDS: "",
      STORAGE_LIMIT_BYTES: "",
      ...c,
      LH_GC_COMMAND: c.LH_GC_ENABLED === "1" ? "/usr/local/bin/shirokuma-server" : "",
      LH_IMAGE: image,
      LH_HOME: home,
    },
  });
}

// Serialise the volume checks, stop, backup and startup on this host.
const lock = home + "/.busy";
mkdirSync(lock);
try {
  switch (action) {
    case "init":
      break;
    case "up": {
      const fresh = home + "/NEW";
      if (!existsSync(fresh)) {
        const { verifyVolumes } = await import("./snapshot.mjs");
        verifyVolumes(run, name, false);
      }
      compose("up", "-d", "--wait", "--wait-timeout", "240");
      if (existsSync(fresh)) unlinkSync(fresh);
      break;
    }
    case "stop":
      compose("stop", "edge");
      compose("stop");
      break;
    case "status":
      compose("ps", "-a");
      break;
    case "restore":
    case "backup": {
      const { snapshot } = await import("./snapshot.mjs");
      await snapshot({ action, name, home, args, run, compose, image, here });
      if (action === "restore") unlinkSync(blocked);
      break;
    }
    default:
      throw Error("unknown command");
  }
} finally {
  rmdirSync(lock);
}
