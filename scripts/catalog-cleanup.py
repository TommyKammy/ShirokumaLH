#!/usr/bin/env python3
"""エンジンのテストが作ったnamespaceとテーブルを、Iceberg RESTのカタログから消す（段階0の計画06a【本番】）。

テストは成功しても、作ったテーブルをすべては消さない（CLONEの複製先、復旧のテストのnamespaceなど）。
namespaceの名前は `d_<UUIDv7の16進>` なので、名前から作った時刻が分かる。`--since` 以降に作られたものだけを対象にする。

    set -a; source ~/.config/shirokumalh/basin.env; set +a
    scripts/catalog-cleanup.py --since 2026-12-01T05:00:00Z          # 一覧だけ（何も消さない）
    scripts/catalog-cleanup.py --since 2026-12-01T05:00:00Z --yes    # テーブルを purge で消し、namespaceも消す
    scripts/catalog-cleanup.py --orphans                             # どのテーブルにも属さないR2のファイルの一覧
    scripts/catalog-cleanup.py --namespace d_... [--namespace ...] [--yes]   # 名前で指定したnamespaceだけ
    scripts/catalog-cleanup.py --list-namespaces                     # いまある最上位のnamespaceの名前（1行に1つ）
    scripts/catalog-cleanup.py --orphans --yes                       # それを消す

Basin Catalog（`catalog.cloudflarestorage.com`）は、`purgeRequested=true` で消してもR2のファイルを消さない
（2026-12-01〜02に確かめた。06aのテストの626個とSF10の約7 GBが残った）。そこで、Basin のときは、どのテーブルにも
使われていないファイルを Cloudflare の API で消す。

消す単位は、テーブルの場所の親（`__r2_data_catalog/<namespaceのUUID>/`、以下「ディレクトリ」）。CLONE の複製先は
元のテーブルの隣（同じディレクトリ）に場所を持ち、元のテーブルのデータファイルを共有する（`crates/engine/src/clone.rs`）。
AddFiles の方式の複製先は、自分の namespace の場所を持ち、マニフェストで元のテーブルのデータファイルを指す。
テーブルの場所だけを見ると、元のテーブルを消した後に、複製先が使うファイルを消してしまう。そこで、カタログに残る
テーブルの場所と、そのメタデータ・すべてのスナップショットのマニフェストリスト・マニフェストが指すファイルの
ディレクトリを「使われている」とし、それ以外のディレクトリだけを消す。読めない参照があれば消さずに止める。

- `--since … --yes`: テーブルとnamespaceを消した後、消したテーブルのディレクトリのうち、残るテーブルがないものを消す。
- `--namespace`: 名前で指定する。エッジが作る namespace（`d_<データベースのID>`）は、IDを乱数の種から作るので、
  名前から作った時刻が分からない（UUIDv7 ではない）。計画09【本番】の `scripts/contracts-prod.sh` は、実行の前後の
  `--list-namespaces` の差で、その回が作った namespace を記録する。
- `--orphans`: `__r2_data_catalog/` の下で、残るテーブルがないディレクトリを探す（以前に消したテーブルの残り）。一覧を
  取り始めた時刻の `ORPHAN_MARGIN` 前より新しいオブジェクトがあるディレクトリは、作っている途中のテーブルのものかも
  しれないので消さない。

環境変数: SHIROKUMA_CATALOG_URI、SHIROKUMA_WAREHOUSE、SHIROKUMA_CATALOG_TOKEN（なければ認証なし。Lakekeeper）。
R2のファイルを消すには、トークンに対象のバケットの R2 の書き込みの権限が要る（basin.env のトークン）。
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
import zlib
from concurrent.futures import ThreadPoolExecutor

NAME = re.compile(r"^d_([0-9a-f]{32})$")
BASIN_HOST = "catalog.cloudflarestorage.com"
CATALOG_PREFIX = "__r2_data_catalog/"
ORPHAN_MARGIN = dt.timedelta(minutes=10)
DIR_REF = re.compile(rb"__r2_data_catalog/([0-9A-Za-z._-]+)/")


def request(method: str, url: str) -> dict:
    # 書き込みが多いと 429 が返る（Basin Catalog、Cloudflare の API）。Retry-After か、倍々の待ちでやり直す。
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
            if (e.code == 429 or e.code >= 500) and attempt < 7:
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


def _varint(buf: bytes, i: int) -> tuple[int, int]:
    n = shift = 0
    while True:
        b = buf[i]
        i += 1
        n |= (b & 0x7F) << shift
        shift += 7
        if b < 0x80:
            return n, i


def _zigzag(buf: bytes, i: int) -> tuple[int, int]:
    n, i = _varint(buf, i)
    return (n >> 1) ^ -(n & 1), i


def snappy_decompress(buf: bytes) -> bytes:
    """Snappy の生の形式（フレームなし）を戻す。Avro の `snappy` の各ブロックは、これに CRC32 の4バイトが続く。"""
    size, i = _varint(buf, 0)
    out = bytearray()
    while i < len(buf):
        tag = buf[i]
        i += 1
        kind = tag & 3
        if kind == 0:
            n = tag >> 2
            if n >= 60:
                extra = n - 59
                n = int.from_bytes(buf[i:i + extra], "little")
                i += extra
            n += 1
            out += buf[i:i + n]
            i += n
            continue
        if kind == 1:
            n = 4 + ((tag >> 2) & 7)
            off = ((tag >> 5) << 8) | buf[i]
            i += 1
        elif kind == 2:
            n = (tag >> 2) + 1
            off = int.from_bytes(buf[i:i + 2], "little")
            i += 2
        else:
            n = (tag >> 2) + 1
            off = int.from_bytes(buf[i:i + 4], "little")
            i += 4
        if off == 0 or off > len(out):
            raise ValueError("bad snappy offset")
        for _ in range(n):  # 重なる複写があるので1バイトずつ
            out.append(out[-off])
    if len(out) != size:
        raise ValueError("bad snappy length")
    return bytes(out)


def avro_blocks(data: bytes) -> bytes:
    """Avro のオブジェクトコンテナのファイルのデータブロックを、伸長してつなげて返す（中身の文字列を探すため）。"""
    if data[:4] != b"Obj\x01":
        raise ValueError("not an Avro file")
    i = 4
    meta: dict[str, bytes] = {}
    while True:
        count, i = _zigzag(data, i)
        if count == 0:
            break
        if count < 0:
            _, i = _zigzag(data, i)
            count = -count
        for _ in range(count):
            klen, i = _zigzag(data, i)
            key = data[i:i + klen].decode()
            i += klen
            vlen, i = _zigzag(data, i)
            meta[key] = data[i:i + vlen]
            i += vlen
    codec = meta.get("avro.codec", b"null").decode()
    sync = data[i:i + 16]
    i += 16
    out = bytearray()
    while i < len(data):
        _, i = _zigzag(data, i)
        size, i = _zigzag(data, i)
        block = data[i:i + size]
        i += size
        if data[i:i + 16] != sync:
            raise ValueError("bad Avro sync marker")
        i += 16
        if codec == "null":
            out += block
        elif codec == "deflate":
            out += zlib.decompress(block, -15)
        elif codec == "snappy":
            out += snappy_decompress(block[:-4])
        else:
            raise ValueError(f"unsupported Avro codec {codec}")
    return bytes(out)


class R2:
    """Basin Catalog のバケットのオブジェクトを、Cloudflare の API で一覧し、消す。"""

    def __init__(self, catalog_uri: str):
        # https://catalog.cloudflarestorage.com/<account>/<bucket>
        parts = [s for s in urllib.parse.urlparse(catalog_uri).path.split("/") if s]
        if len(parts) < 2:
            raise SystemExit(f"cannot read the account and bucket from SHIROKUMA_CATALOG_URI ({len(parts)} path segments)")
        self.bucket = parts[1]
        self.base = f"https://api.cloudflare.com/client/v4/accounts/{parts[0]}/r2/buckets/{parts[1]}/objects"

    def directory(self, location: str) -> str | None:
        """テーブルの場所（`s3://<bucket>/__r2_data_catalog/<ns>/<table>`）のディレクトリ（`__r2_data_catalog/<ns>/`）。
        このバケットの `__r2_data_catalog/` の下で、2段以上の深さでなければ None（消す範囲を広げない）。"""
        u = urllib.parse.urlparse(location)
        parts = [x for x in u.path.split("/") if x]
        if u.scheme not in ("s3", "s3a", "r2") or u.netloc != self.bucket:
            return None
        if len(parts) < 3 or parts[0] + "/" != CATALOG_PREFIX:
            return None
        return f"{parts[0]}/{parts[1]}/"

    def list(self, prefix: str) -> list[dict]:
        objs: list[dict] = []
        cursor = None
        while True:
            q = {"per_page": "1000", "prefix": prefix}
            if cursor:
                q["cursor"] = cursor
            page = request("GET", f"{self.base}?{urllib.parse.urlencode(q)}")
            objs.extend(page.get("result") or [])
            info = page.get("result_info") or {}
            cursor = info.get("cursor")
            if not info.get("is_truncated") or not cursor:
                return objs

    def get(self, key: str) -> bytes:
        req = urllib.request.Request(
            f"{self.base}/{urllib.parse.quote(key, safe='')}",
            headers={"User-Agent": "shirokumalh-catalog-cleanup/0",
                     "Authorization": f"Bearer {os.environ.get('SHIROKUMA_CATALOG_TOKEN', '')}"},
        )
        for attempt in range(8):
            try:
                with urllib.request.urlopen(req, timeout=120) as resp:
                    return resp.read()
            except urllib.error.HTTPError as e:
                if (e.code == 429 or e.code >= 500) and attempt < 7:
                    time.sleep(2 ** attempt)
                    continue
                raise SystemExit(f"GET {key}: HTTP {e.code}; cannot read a table's references, not deleting files")
        raise SystemExit(f"GET {key}: still rate limited")

    def keys_in(self, data: bytes, suffix: bytes) -> list[str]:
        """`data` の中の、このバケットの `s3://<bucket>/…<suffix>` を、キーにして返す。"""
        pat = re.compile(rb"s3a?://" + re.escape(self.bucket.encode()) + rb"/([!-~]+?" + re.escape(suffix) + rb")")
        return sorted({m.group(1).decode() for m in pat.finditer(data)})

    def delete(self, keys: list[str]) -> None:
        def one(k: str) -> None:
            request("DELETE", f"{self.base}/{urllib.parse.quote(k, safe='')}")

        with ThreadPoolExecutor(8) as ex:
            list(ex.map(one, keys))


def size(objs: list[dict]) -> str:
    return f"{len(objs)} object(s), {sum(int(o.get('size') or 0) for o in objs) / 1e6:.1f} MB"


def table_location(root: str, ns: str, t: str) -> str | None:
    return (request("GET", f"{root}/namespaces/{ns}/tables/{t}").get("metadata") or {}).get("location")


def referenced_directories(r2: R2, metadata: dict, seen: set[str]) -> set[str]:
    """テーブルのメタデータと、すべてのスナップショットのマニフェストリスト・マニフェストが指すディレクトリ。
    AddFiles の複製先は、元のテーブルのデータファイルをマニフェストで指す。`seen` は読んだマニフェスト（重複を避ける）。"""
    text = json.dumps(metadata).encode()
    dirs = {m.group(1).decode() for m in DIR_REF.finditer(text)}
    for snap in metadata.get("snapshots") or []:
        ml = snap.get("manifest-list")
        if not ml:
            raise SystemExit(f"snapshot {snap.get('snapshot-id')} has no manifest list; not deleting files")
        lists = r2.keys_in(ml.encode(), b".avro")
        if len(lists) != 1:
            raise SystemExit(f"manifest list {ml!r} is outside this bucket; not deleting files")
        if lists[0] in seen:
            continue
        seen.add(lists[0])
        try:
            listed = avro_blocks(r2.get(lists[0]))
        except ValueError as e:
            raise SystemExit(f"cannot read manifest list {lists[0]}: {e}; not deleting files")
        dirs |= {m.group(1).decode() for m in DIR_REF.finditer(listed)}
        for manifest in r2.keys_in(listed, b".avro"):
            if manifest in seen:
                continue
            seen.add(manifest)
            try:
                body = avro_blocks(r2.get(manifest))
            except ValueError as e:
                raise SystemExit(f"cannot read manifest {manifest}: {e}; not deleting files")
            dirs |= {m.group(1).decode() for m in DIR_REF.finditer(body)}
    return {f"{CATALOG_PREFIX}{d}/" for d in dirs}


def live_directories(root: str, r2: R2) -> set[str]:
    """カタログに残るすべてのテーブルが使うディレクトリ（場所と、マニフェストが指すファイル）。
    分からないテーブルがあれば止める（消しすぎないため）。"""
    live: set[str] = set()
    seen: set[str] = set()
    for ns in paged(f"{root}/namespaces", "namespaces"):
        name = urllib.parse.quote("\x1f".join(ns), safe="")
        for t in paged(f"{root}/namespaces/{name}/tables", "identifiers"):
            metadata = request("GET", f"{root}/namespaces/{name}/tables/{urllib.parse.quote(t['name'], safe='')}").get("metadata") or {}
            loc = metadata.get("location")
            d = r2.directory(loc) if loc else None
            if d is None:
                raise SystemExit(f"table {'.'.join(ns)}.{t['name']} has location {loc!r} outside {CATALOG_PREFIX}; not deleting files")
            live.add(d)
            live |= referenced_directories(r2, metadata, seen)
    return live


def sweep(root: str, r2: R2, yes: bool, only: set[str] | None, margin: dt.timedelta) -> None:
    """残るテーブルがないディレクトリのオブジェクトを一覧し、`yes` なら消す。`only` があれば、そのディレクトリだけ。"""
    started = dt.datetime.now(dt.timezone.utc)
    live = live_directories(root, r2)
    cutoff = started - margin
    groups: dict[str, list[dict]] = {}
    for o in r2.list(CATALOG_PREFIX):
        parts = o["key"].split("/")
        if len(parts) < 3:
            continue
        groups.setdefault(f"{parts[0]}/{parts[1]}/", []).append(o)
    found: dict[str, list[dict]] = {}
    for d, objs in groups.items():
        if d in live or (only is not None and d not in only):
            continue
        newest = max(dt.datetime.fromisoformat(o["last_modified"].replace("Z", "+00:00")) for o in objs)
        if newest < cutoff:
            found[d] = objs
    total = [o for objs in found.values() for o in objs]
    print(f"{len(live)} directory(ies) still used by tables; unused under {CATALOG_PREFIX}: {size(total)}")
    for d, objs in sorted(found.items()):
        print(f"  {d}: {size(objs)}")
    if yes and total:
        r2.delete([o["key"] for o in total])
        print(f"deleted {len(total)} object(s)")


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("--since", help="この時刻（ISO 8601、UTC）以降に作られたnamespaceを対象にする")
    p.add_argument("--orphans", action="store_true", help="どのテーブルにも属さないR2のファイルを対象にする（Basinだけ）")
    p.add_argument("--namespace", action="append", default=[], help="名前で指定したnamespaceを対象にする（繰り返せる）")
    p.add_argument("--list-namespaces", action="store_true", help="最上位のnamespaceの名前を1行に1つ出す（何も消さない）")
    p.add_argument("--yes", action="store_true", help="一覧だけでなく、実際に消す")
    a = p.parse_args()
    if [bool(a.since), a.orphans, bool(a.namespace), a.list_namespaces].count(True) != 1:
        p.error("pass exactly one of --since, --orphans, --namespace or --list-namespaces")
    base = os.environ["SHIROKUMA_CATALOG_URI"].rstrip("/")
    r2 = R2(base) if urllib.parse.urlparse(base).hostname == BASIN_HOST else None
    warehouse = os.environ.get("SHIROKUMA_WAREHOUSE", "")
    config = request("GET", f"{base}/v1/config?warehouse={urllib.parse.quote(warehouse, safe='')}")
    prefix = (config.get("overrides") or {}).get("prefix") or (config.get("defaults") or {}).get("prefix") or ""
    root = f"{base}/v1/{prefix}" if prefix else f"{base}/v1"

    if a.orphans:
        if r2 is None:
            p.error("--orphans works only with Basin Catalog")
        sweep(root, r2, a.yes, None, ORPHAN_MARGIN)
        if not a.yes:
            print("dry run: nothing was deleted (pass --yes to delete)")
        return 0

    namespaces = [ns[0] for ns in paged(f"{root}/namespaces", "namespaces") if len(ns) == 1]
    if a.list_namespaces:
        for ns in sorted(namespaces):
            print(ns)
        return 0
    if a.namespace:
        missing = [ns for ns in a.namespace if ns not in namespaces]
        for ns in missing:
            print(f"  {ns}: not in the catalog (already deleted?)")
        targets = [ns for ns in a.namespace if ns in namespaces]
        print(f"{len(targets)} namespace(s) named (of {len(namespaces)}):")
    else:
        since = dt.datetime.fromisoformat(a.since.replace("Z", "+00:00"))
        targets = [ns for ns in namespaces if created_at(ns) is not None and created_at(ns) >= since]
        print(f"{len(targets)} namespace(s) created since {since.isoformat()} (of {len(namespaces)}):")
    dropped: set[str] = set()
    for ns in targets:
        tables = [t["name"] for t in paged(f"{root}/namespaces/{ns}/tables", "identifiers")]
        when = created_at(ns)
        print(f"  {ns}{f' (created {when.isoformat()})' if when else ''}: {len(tables)} table(s)")
        for t in tables:
            if r2 is not None:
                loc = table_location(root, ns, t)
                d = r2.directory(loc) if loc else None
                if d is None:
                    print(f"    {t}  (location {loc!r} is not under {CATALOG_PREFIX}; its files are left alone)")
                else:
                    dropped.add(d)
                    print(f"    {t}  in {d}")
            else:
                print(f"    {t}")
            if a.yes:
                request("DELETE", f"{root}/namespaces/{ns}/tables/{t}?purgeRequested=true")
        if a.yes:
            request("DELETE", f"{root}/namespaces/{ns}")
    if r2 is not None and dropped:
        if a.yes:
            # 消したテーブルのディレクトリだけ。消した直後なので、時間の余裕は取らない。
            sweep(root, r2, True, dropped, dt.timedelta(0))
        else:
            print(f"files: after dropping, {len(dropped)} directory(ies) are deleted unless a remaining table still uses them")
    if not a.yes:
        print("dry run: nothing was deleted (pass --yes to delete)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
