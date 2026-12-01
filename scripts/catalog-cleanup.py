#!/usr/bin/env python3
"""エンジンのテストが作ったnamespaceとテーブルを、Iceberg RESTのカタログから消す（段階0の計画06a【本番】）。

テストは成功しても、作ったテーブルをすべては消さない（CLONEの複製先、復旧のテストのnamespaceなど）。
namespaceの名前は `d_<UUIDv7の16進>` なので、名前から作った時刻が分かる。`--since` 以降に作られたものだけを対象にする。

    set -a; source ~/.config/shirokumalh/basin.env; set +a
    scripts/catalog-cleanup.py --since 2026-12-01T05:00:00Z          # 一覧だけ（何も消さない）
    scripts/catalog-cleanup.py --since 2026-12-01T05:00:00Z --yes    # テーブルを purge で消し、namespaceも消す

環境変数: SHIROKUMA_CATALOG_URI、SHIROKUMA_WAREHOUSE、SHIROKUMA_CATALOG_TOKEN（なければ認証なし。Lakekeeper）。
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

NAME = re.compile(r"^d_([0-9a-f]{32})$")


def request(method: str, url: str) -> dict:
    # 書き込みが多いとカタログが 429 を返す（Basin Catalog）。Retry-After か、倍々の待ちでやり直す。
    for attempt in range(8):
        req = urllib.request.Request(url, method=method, headers={"User-Agent": "shirokumalh-catalog-cleanup/0"})
        token = os.environ.get("SHIROKUMA_CATALOG_TOKEN")
        if token:
            req.add_header("Authorization", f"Bearer {token}")
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:
                body = resp.read()
                return json.loads(body) if body else {}
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return {}
            if e.code == 429 and attempt < 7:
                retry_after = e.headers.get("Retry-After")
                time.sleep(float(retry_after) if retry_after and retry_after.isdigit() else 2 ** attempt)
                continue
            raise SystemExit(f"{method} {url.split('?')[0]}: HTTP {e.code} {e.read()[:300]!r}")
    raise SystemExit(f"{method} {url.split('?')[0]}: still rate limited")


def paged(url: str, key: str) -> list:
    """`next-page-token` をたどって、一覧をすべて取る（Iceberg RESTの一覧はページに分かれる）。"""
    items: list = []
    token = None
    while True:
        sep = "&" if "?" in url else "?"
        page = request("GET", url + (f"{sep}pageToken={urllib.parse.quote(token, safe='')}" if token else ""))
        items.extend(page.get(key, []))
        token = page.get("next-page-token")
        if not token:
            return items


def created_at(namespace: str) -> dt.datetime | None:
    m = NAME.match(namespace)
    if m is None:
        return None
    hex_id = m.group(1)
    if hex_id[12] != "7":
        return None  # UUIDv7 でないID（時刻が分からないので対象にしない）
    millis = int(hex_id[:12], 16)  # UUIDv7 の先頭48ビットはミリ秒
    try:
        return dt.datetime.fromtimestamp(millis / 1000, tz=dt.timezone.utc)
    except (OverflowError, OSError, ValueError):
        return None


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("--since", required=True, help="この時刻（ISO 8601、UTC）以降に作られたnamespaceを対象にする")
    p.add_argument("--yes", action="store_true", help="一覧だけでなく、実際に消す")
    a = p.parse_args()
    since = dt.datetime.fromisoformat(a.since.replace("Z", "+00:00"))
    base = os.environ["SHIROKUMA_CATALOG_URI"].rstrip("/")
    warehouse = os.environ.get("SHIROKUMA_WAREHOUSE", "")
    config = request("GET", f"{base}/v1/config?warehouse={urllib.parse.quote(warehouse, safe='')}")
    prefix = (config.get("overrides") or {}).get("prefix") or (config.get("defaults") or {}).get("prefix") or ""
    root = f"{base}/v1/{prefix}" if prefix else f"{base}/v1"

    namespaces = [ns[0] for ns in paged(f"{root}/namespaces", "namespaces") if len(ns) == 1]
    targets = [ns for ns in namespaces if created_at(ns) is not None and created_at(ns) >= since]
    print(f"{len(targets)} namespace(s) created since {since.isoformat()} (of {len(namespaces)}):")
    for ns in targets:
        tables = [t["name"] for t in paged(f"{root}/namespaces/{ns}/tables", "identifiers")]
        print(f"  {ns} (created {created_at(ns).isoformat()}): {len(tables)} table(s)")
        for t in tables:
            print(f"    {t}")
            if a.yes:
                request("DELETE", f"{root}/namespaces/{ns}/tables/{t}?purgeRequested=true")
        if a.yes:
            request("DELETE", f"{root}/namespaces/{ns}")
    if not a.yes:
        print("dry run: nothing was deleted (pass --yes to delete)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
