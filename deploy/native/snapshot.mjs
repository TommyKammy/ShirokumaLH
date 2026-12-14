// Cold backup. Authenticate the entire archive before letting tar or Compose read it.
import { createCipheriv, createDecipheriv, randomBytes } from "node:crypto";
import {
  createReadStream,
  createWriteStream,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { open } from "node:fs/promises";
import { pipeline } from "node:stream/promises";

const volumes = ["pg", "objects", "edge"];
const inspect = { stdio: ["ignore", "pipe", "inherit"] };
export function verifyVolumes(run, name, offline) {
  for (const vol of volumes) {
    const id = name + "_" + vol;
    const labels = JSON.parse(run("docker", ["volume", "inspect", "--format", "{{json .Labels}}", id], inspect));
    if (labels?.["com.docker.compose.project"] !== name || labels["com.docker.compose.volume"] !== vol)
      throw Error("volume owner mismatch");
    if (offline && run("docker", ["ps", "-q", "--filter", "volume=" + id], inspect)) throw Error("volume in use");
  }
}

async function archive(path, flags, work) {
  const handle = await open(path, flags);
  try {
    await work(handle);
  } finally {
    await handle.close();
  }
}

export async function snapshot({ action, name, home, args, run, compose, here }) {
  if (args.length !== 2) throw Error(action + " DIR ARCHIVE KEYFILE");
  const [path, keyfile] = args;
  const tmp = mkdtempSync(home + "/.staging-");
  const plain = tmp + "/snapshot.tar";
  const mounts = volumes.flatMap((vol) => ["-v", name + "_" + vol + ":/data/" + vol]);
  const helper = ["run", "--rm", "--network", "none", "-w", "/data"];
  const check =
    'test "$(cat pg/PG_VERSION)" = 17 && test ! -e pg/postmaster.pid && test -s edge/account.sqlite && test -s edge/auth.sqlite && test -n "$(ls -A objects)" || exit 1';
  try {
    if (action === "backup") {
      verifyVolumes(run, name, false);
      const key = randomBytes(32);
      writeFileSync(keyfile, key, { flag: "wx" });
      const iv = randomBytes(12);
      await archive(path, "wx", async (out) => {
        compose("stop", "edge");
        compose("stop");
        verifyVolumes(run, name, true);
        await archive(plain, "wx", async (tar) => {
          run(
            "docker",
            [
              ...helper,
              ...mounts.map((m) => (m.includes(":") ? m + ":ro" : m)),
              "-v",
              home + "/config.json:/data/config/config.json:ro",
              "node:24-alpine",
              "sh",
              "-ec",
              check + "; tar -cf - pg objects edge config/config.json",
            ],
            { stdio: ["ignore", tar.fd, "inherit"] },
          );
        });
        // GCM limits a single message to 2^39 - 256 bits.
        if (statSync(plain).size > 2 ** 36 - 32) throw Error("archive exceeds the single-message limit");
        const cipher = createCipheriv("aes-256-gcm", key, iv);
        await out.writeFile(iv);
        await pipeline(createReadStream(plain), cipher, createWriteStream(path, { fd: out.fd, autoClose: false }));
        await out.writeFile(cipher.getAuthTag());
        await out.sync();
      });
      console.log("Backup sealed. Keep the key separately. Source remains stopped.");
      return;
    }
    if (statSync(keyfile).mode & 0o077) throw Error("private key file required (0600)");
    const key = readFileSync(keyfile);
    await archive(path, "r", async (src) => {
      const { size } = await src.stat();
      if (size <= 28) throw Error("truncated archive");
      const iv = Buffer.alloc(12),
        tag = Buffer.alloc(16);
      await src.read(iv, 0, 12, 0);
      await src.read(tag, 0, 16, size - 16);
      const decipher = createDecipheriv("aes-256-gcm", key, iv);
      decipher.setAuthTag(tag);
      await pipeline(
        src.createReadStream({ start: 12, end: size - 17, autoClose: false }),
        decipher,
        createWriteStream(plain, { flags: "wx" }),
      );
    });
    await archive(plain, "r", async (tar) => {
      const config = JSON.parse(
        run("docker", [...helper, "-i", "node:24-alpine", "tar", "-xOf", "-", "config/config.json"], {
          stdio: [tar.fd, "pipe", "inherit"],
        }),
      );
      config.BETTER_AUTH_SECRET = randomBytes(32).toString("hex");
      writeFileSync(home + "/config.json", JSON.stringify(config, null, 2), { flag: "wx" });
    });
    // Only fresh, independently named volumes. Create containers without starting the services.
    if (run("docker", ["volume", "ls", "-q", "--filter", "name=" + name], inspect))
      throw Error("instance already exists");
    compose("create", "--no-build");
    verifyVolumes(run, name, true);
    await archive(plain, "r", async (tar) => {
      run(
        "docker",
        [...helper, "-i", ...mounts, "node:24-alpine", "sh", "-ec", "tar -xf - pg objects edge; " + check],
        { stdio: [tar.fd, "inherit", "inherit"] },
      );
    });
    run(
      "docker",
      [
        ...helper,
        "-i",
        "--user",
        "node",
        "-v",
        name + "_edge:/state",
        "-v",
        here + "../clear-auth.sql:/clear-auth.sql:ro",
        "node:24-alpine",
        "node",
        "--input-type=module",
      ],
      { input: readFileSync(here + "reset.mjs"), stdio: ["pipe", "inherit", "inherit"] },
    );
    console.log("Restored offline. Keep ingress and cleanup disabled until reconciliation.");
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}
