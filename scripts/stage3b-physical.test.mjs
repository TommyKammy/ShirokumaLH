import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";
import {
  assertKeysUnderPrefix, buildBackupIndex, makeTableKey, parseS3Uri, sha256,
} from "./stage3b-physical.mjs";

test("S3 URIs and physical table keys are validated", () => {
  assert.deepEqual(parseS3Uri("s3://warehouse/d_x/t/meta.json", "warehouse"), {
    bucket: "warehouse",
    key: "d_x/t/meta.json",
  });
  assert.throws(() => parseS3Uri("s3://warehouse/../escape"), /unsafe key/);
  assert.throws(() => parseS3Uri("s3://warehouse/a", "other"), /foreign bucket/);
  assert.throws(() => parseS3Uri("http://warehouse/a"), /invalid s3 URI/);
  assert.throws(() => parseS3Uri("s3://Bad_Bucket/a"), /invalid bucket/);
  assert.equal(makeTableKey("d_abc", "t_def"), "d_abc/tables/t_def");
  assert.throws(() => makeTableKey("db.schema", "t_def"), /invalid table key/);
  assert.throws(() => makeTableKey("d_abc", "bad-name"), /invalid table key/);
});

test("backup index normalizes a quiescent inventory and rejects unsafe shapes", () => {
  const objects = {
    "b/data.parquet": sha256(Buffer.from("parquet")),
    "a/metadata.json": sha256(Buffer.from("metadata")),
  };
  const index = buildBackupIndex({
    bucket: "warehouse",
    tables: { "d_abc/tables/t_def": "s3://warehouse/a/x.metadata.json" },
    objects,
  });
  assert.equal(index.bucket, "warehouse");
  assert.equal(index.quiescent, true);
  assert.equal(index.unsettled, 0);
  assert.deepEqual(Object.keys(index.objects), ["a/metadata.json", "b/data.parquet"]);
  assert.throws(
    () => buildBackupIndex({ bucket: "warehouse", tables: {}, objects }),
    /empty tables inventory/,
  );
  assert.throws(
    () => buildBackupIndex({
      bucket: "warehouse",
      tables: { "d_abc/tables/t_def": "s3://warehouse/a/x.metadata.json" },
      objects: {},
    }),
    /empty object inventory/,
  );
  assert.throws(
    () => buildBackupIndex({
      bucket: "warehouse",
      tables: { "d_abc/tables/t_def": "s3://warehouse/a/not-metadata.json" },
      objects,
    }),
    /invalid table metadata URI/,
  );
  assert.throws(
    () => buildBackupIndex({
      bucket: "warehouse",
      tables: { "d_abc/tables/t_def": "s3://other/a/x.metadata.json" },
      objects,
    }),
    /foreign bucket/,
  );
  assert.throws(
    () => buildBackupIndex({
      bucket: "warehouse",
      tables: { "d_abc/tables/t_def": "s3://warehouse/a/x.metadata.json" },
      objects: { "a/../b": sha256(Buffer.from("x")) },
    }),
    /unsafe object key/,
  );
  assert.throws(
    () => buildBackupIndex({
      bucket: "warehouse",
      tables: { "d_abc/tables/t_def": "s3://warehouse/a/x.metadata.json" },
      objects: { "a/b": "not-a-checksum" },
    }),
    /invalid checksum/,
  );
});

test("sha256 matches Node's crypto digest", () => {
  assert.equal(
    sha256(Buffer.from("abc")),
    createHash("sha256").update("abc").digest("hex"),
  );
});

test("cleanup accepts only keys under the complete dedicated prefix", () => {
  const prefix = "01234567-89ab-cdef-0123-456789abcdef/";
  assert.doesNotThrow(() => assertKeysUnderPrefix(prefix, [
    `${prefix}metadata/00000-test.metadata.json`,
    `${prefix}data/part-00000.parquet`,
  ]));
  assert.doesNotThrow(() => assertKeysUnderPrefix(prefix, []));
  assert.throws(() => assertKeysUnderPrefix("01234567-89ab-cdef-0123-456789abcdef", ["a/b"]), /must end with/);
  assert.throws(() => assertKeysUnderPrefix("../other/", ["../other/x"]), /invalid dedicated prefix/);
  assert.throws(
    () => assertKeysUnderPrefix(prefix, [`${prefix}metadata/ok.json`, "other-table/metadata/x.json"]),
    /keys outside dedicated prefix/,
  );
  assert.throws(
    () => assertKeysUnderPrefix(prefix, [`${prefix}metadata/ok.json`, `${prefix}../escape`]),
    /keys outside dedicated prefix/,
  );
  assert.throws(
    () => assertKeysUnderPrefix(prefix, [`${prefix}metadata/ok.json`, `${prefix}`]),
    /keys outside dedicated prefix/,
  );
});
