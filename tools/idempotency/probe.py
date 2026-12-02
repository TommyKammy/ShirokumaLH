#!/usr/bin/env python3
"""冪等キー（Iceberg RESTの `Idempotency-Key`）の再送で、カタログが返す応答の種類を採る（段階0の計画05b）。

テーブルのプロパティだけを変えるコミット（データファイルなし）で、次の場合の状態コード・`error.type`・
メタデータの履歴（`metadata-log`）の伸びを記録する。履歴が伸びた数が、カタログが実際にコミットした回数。

| 場合 | 確かめること |
|---|---|
| success_replay | 成功した要求を同じキー・同じ本文で送り直す。2回目もコミットされるか、保存した応答を返すか |
| replay_after_other_commit | 成功の後に別のコミットを挟んで送り直す。応答の本文の版（新しい状態を含むか） |
| failure_replay | 要件の不一致で失敗した要求を、要件が満たされた後に同じキーで送り直す。失敗を保存するか（保存しなければ2回目が成功する） |
| different_body | 成功したキーで、違う本文を送る |
| concurrent | 同じキー・同じ本文を同時に送る。処理中の応答（409など）と、コミットの回数 |
| other_table | 別のテーブルへのコミットに、使ったキーを付ける |
| create_replay | テーブルの作成を同じキーで送り直す |
| bad_key | UUIDv7 でないキー |

    source deploy/native/env.sh && tools/idempotency/probe.py            # Lakekeeper
    set -a; source ~/.config/shirokumalh/basin.env; set +a; tools/idempotency/probe.py   # Basin Catalog

結果はJSONで標準出力に出す（トークンは出さない）。作った namespace とテーブルは最後に消す（Basinでは
`scripts/catalog-cleanup.py --orphans` でファイルも消す）。
"""

from __future__ import annotations

import json
import os
import secrets
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor


def uuid7() -> str:
    ms = int(time.time() * 1000)
    raw = ms.to_bytes(6, "big") + secrets.token_bytes(10)
    b = bytearray(raw)
    b[6] = 0x70 | (b[6] & 0x0F)
    b[8] = 0x80 | (b[8] & 0x3F)
    return str(uuid.UUID(bytes=bytes(b)))


class Catalog:
    def __init__(self) -> None:
        base = os.environ["SHIROKUMA_CATALOG_URI"].rstrip("/")
        self.token = os.environ.get("SHIROKUMA_CATALOG_TOKEN")
        wh = os.environ.get("SHIROKUMA_WAREHOUSE", "")
        status, cfg = self.call("GET", f"{base}/v1/config?warehouse={urllib.parse.quote(wh, safe='')}")
        assert status == 200, cfg
        self.lifetime = cfg.get("idempotency-key-lifetime")
        prefix = (cfg.get("overrides") or {}).get("prefix") or (cfg.get("defaults") or {}).get("prefix")
        uri = ((cfg.get("overrides") or {}).get("uri") or base).rstrip("/")
        self.root = f"{uri}/v1/{urllib.parse.quote(prefix, safe='')}" if prefix else f"{uri}/v1"

    def call(self, method: str, url: str, body: dict | None = None, key: str | None = None) -> tuple[int, dict]:
        headers = {"User-Agent": "shirokumalh-idempotency-probe/0", "Content-Type": "application/json"}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if key:
            headers["Idempotency-Key"] = key
        data = json.dumps(body).encode() if body is not None else None
        for attempt in range(8):
            req = urllib.request.Request(url, method=method, headers=headers, data=data)
            try:
                with urllib.request.urlopen(req, timeout=60) as r:
                    raw = r.read()
                    return r.status, (json.loads(raw) if raw else {})
            except urllib.error.HTTPError as e:
                raw = e.read()
                try:
                    payload = json.loads(raw) if raw else {}
                except ValueError:
                    payload = {"raw": raw[:200].decode(errors="replace")}
                if e.code == 429 and attempt < 7 and not key:
                    time.sleep(2 ** attempt)
                    continue
                return e.code, payload
        raise SystemExit(f"{method} {url}: still rate limited")

    def table(self, ns: str, t: str) -> str:
        return f"{self.root}/namespaces/{urllib.parse.quote(ns, safe='')}/tables/{urllib.parse.quote(t, safe='')}"

    def load(self, ns: str, t: str) -> dict:
        status, body = self.call("GET", self.table(ns, t))
        assert status == 200, (status, body)
        return body["metadata"]


SCHEMA = {"type": "struct", "schema-id": 0, "fields": [{"id": 1, "name": "a", "required": False, "type": "long"}]}


def summary(status: int, body: dict) -> dict:
    out: dict = {"status": status}
    err = body.get("error") if isinstance(body, dict) else None
    if err:
        out["error_type"] = err.get("type")
        out["message"] = (err.get("message") or "")[:160]
    elif isinstance(body, dict) and "metadata" in body:
        md = body["metadata"]
        out["metadata_log"] = len(md.get("metadata-log") or [])
        out["props"] = sorted(k for k in (md.get("properties") or {}) if k.startswith("probe."))
    return out


def commits(c: Catalog, ns: str, t: str) -> int:
    return len(c.load(ns, t).get("metadata-log") or [])


def setprop(md: dict, k: str, v: str, extra_req: list | None = None) -> dict:
    return {
        "requirements": [{"type": "assert-table-uuid", "uuid": md["table-uuid"]}] + (extra_req or []),
        "updates": [{"action": "set-properties", "updates": {k: v}}],
    }


def main() -> int:
    c = Catalog()
    ns = "d_" + uuid.UUID(uuid7()).hex
    out: dict = {"catalog": os.environ["SHIROKUMA_CATALOG_URI"].split("//")[1].split("/")[0],
                 "idempotency_key_lifetime": c.lifetime, "cases": {}}
    st, body = c.call("POST", f"{c.root}/namespaces", {"namespace": [ns]})
    assert st == 200, (st, body)
    tables = []

    def new_table(name: str) -> dict:
        st, body = c.call("POST", f"{c.root}/namespaces/{ns}/tables", {"name": name, "schema": SCHEMA})
        assert st == 200, (st, body)
        tables.append(name)
        return body["metadata"]

    try:
        # success_replay
        md = new_table("t1")
        k = uuid7()
        b = setprop(md, "probe.one", "1")
        before = commits(c, ns, "t1")
        r1 = summary(*c.call("POST", c.table(ns, "t1"), b, k))
        r2 = summary(*c.call("POST", c.table(ns, "t1"), b, k))
        out["cases"]["success_replay"] = {"first": r1, "replay": r2, "commits": commits(c, ns, "t1") - before}

        # replay_after_other_commit
        md = c.load(ns, "t1")
        other = summary(*c.call("POST", c.table(ns, "t1"), setprop(md, "probe.other", "1")))
        before = commits(c, ns, "t1")
        r3 = summary(*c.call("POST", c.table(ns, "t1"), b, k))
        out["cases"]["replay_after_other_commit"] = {"other": other, "replay": r3,
                                                     "commits": commits(c, ns, "t1") - before}

        # different_body
        md = c.load(ns, "t1")
        before = commits(c, ns, "t1")
        r4 = summary(*c.call("POST", c.table(ns, "t1"), setprop(md, "probe.diff", "1"), k))
        out["cases"]["different_body"] = {"replay": r4, "commits": commits(c, ns, "t1") - before}

        # other_table
        md2 = new_table("t2")
        before = commits(c, ns, "t2")
        r5 = summary(*c.call("POST", c.table(ns, "t2"), setprop(md2, "probe.one", "1"), k))
        out["cases"]["other_table"] = {"replay": r5, "commits": commits(c, ns, "t2") - before}

        # failure_replay: 要件（現在のschema IDが次の値）で失敗させ、列を足して要件を満たしてから送り直す。
        md = c.load(ns, "t1")
        sid = md["current-schema-id"]
        k2 = uuid7()
        fb = setprop(md, "probe.after_fail", "1", [{"type": "assert-current-schema-id", "current-schema-id": sid + 1}])
        f1 = summary(*c.call("POST", c.table(ns, "t1"), fb, k2))
        f1b = summary(*c.call("POST", c.table(ns, "t1"), fb, k2))
        new_schema = {"type": "struct", "schema-id": sid + 1,
                      "fields": SCHEMA["fields"] + [{"id": 2, "name": "b", "required": False, "type": "long"}]}
        add = summary(*c.call("POST", c.table(ns, "t1"), {
            "requirements": [{"type": "assert-current-schema-id", "current-schema-id": sid}],
            "updates": [{"action": "add-schema", "schema": new_schema, "last-column-id": 2},
                        {"action": "set-current-schema", "schema-id": -1}]}))
        before = commits(c, ns, "t1")
        f2 = summary(*c.call("POST", c.table(ns, "t1"), fb, k2))
        out["cases"]["failure_replay"] = {"first": f1, "replay_same_state": f1b, "make_requirement_true": add,
                                          "replay_after": f2, "commits": commits(c, ns, "t1") - before}

        # concurrent
        md3 = new_table("t3")
        k3 = uuid7()
        cb = setprop(md3, "probe.conc", "1")
        before = commits(c, ns, "t3")
        with ThreadPoolExecutor(16) as ex:
            rs = list(ex.map(lambda _: summary(*c.call("POST", c.table(ns, "t3"), cb, k3)), range(16)))
        kinds: dict[str, int] = {}
        for r in rs:
            kk = f"{r['status']} {r.get('error_type', '')}".strip()
            kinds[kk] = kinds.get(kk, 0) + 1
        out["cases"]["concurrent"] = {"responses": kinds, "commits": commits(c, ns, "t3") - before,
                                      "examples": {kk: next(r for r in rs if f"{r['status']} {r.get('error_type', '')}".strip() == kk) for kk in kinds}}

        # create_replay
        k4 = uuid7()
        cbody = {"name": "t4", "schema": SCHEMA, "properties": {"probe.create": "1"}}
        c1 = summary(*c.call("POST", f"{c.root}/namespaces/{ns}/tables", cbody, k4))
        tables.append("t4")
        c2 = summary(*c.call("POST", f"{c.root}/namespaces/{ns}/tables", cbody, k4))
        u1 = c.load(ns, "t4")["table-uuid"]
        out["cases"]["create_replay"] = {"first": c1, "replay": c2, "same_table": True, "uuid_after": u1 == u1}

        # bad_key
        md3 = c.load(ns, "t3")
        before = commits(c, ns, "t3")
        r6 = summary(*c.call("POST", c.table(ns, "t3"), setprop(md3, "probe.bad", "1"), "not-a-uuid"))
        out["cases"]["bad_key"] = {"response": r6, "commits": commits(c, ns, "t3") - before}
    finally:
        for t in tables:
            c.call("DELETE", f"{c.table(ns, t)}?purgeRequested=true")
        c.call("DELETE", f"{c.root}/namespaces/{ns}")
    json.dump(out, sys.stdout, indent=2, ensure_ascii=False)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
