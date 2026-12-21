// LH_TEST=sf1 bash scripts/stage-contracts.sh
import assert from "node:assert/strict";
import { query, cli, home, storage, base, target } from "./stage-fixture.mjs";
import { loadSF1 } from "./sf1.mjs";

assert.ok((await storage.fetch(base, { method: "PUT" })).ok);
try {
  await loadSF1({ query, cli, home, target });
} finally {
  // Only the random, local bucket created above.
  const list = await (await storage.fetch(base + "?list-type=2")).text();
  for (const [, key] of list.matchAll(/<Key>(stages\/[a-f0-9]+\/sf1\/[a-z0-9_.]+)<\/Key>/g))
    assert.ok((await storage.fetch(base + "/" + key, { method: "DELETE" })).ok);
  assert.ok((await storage.fetch(base, { method: "DELETE" })).ok);
}
