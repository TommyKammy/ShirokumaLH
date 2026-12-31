"""Offline copy of the validated Superset dashboard. No live connection data."""

import base64
import tempfile
from pathlib import Path


def report(tmp, tlc, scale, ms, rss, counts, display):
    name = "tlc-10m" if scale else "tlc" if tlc else "sales"
    title = "NYC TLC Yellow Taxi" if tlc else "合成売上"
    rows = scale or (10000 if tlc else 1000)
    out = Path("target/demo-bi")
    if out.is_symlink() or out.parent.is_symlink():
        raise ValueError("Unexpected BI output symlink")
    out.mkdir(exist_ok=True, parents=True)
    image = base64.b64encode((tmp / "dashboard.png").read_bytes()).decode()
    readers = "".join(
        f"<tr><th>{name}</th><td>{old:,}</td><td>{new:,}</td></tr>"
        for name, (old, new) in zip(
            ("Superset 1", "Superset 2", "Python"), counts, strict=True
        )
    )
    peaks = "".join(
        f"<tr><th>{label}</th><td>{rss[key] / 1024:,.1f} MiB</td></tr>"
        for key, label in [
            ("engine", "SQL engine"),
            ("node", "Node Edge"),
            ("superset", "Superset"),
            ("python", "Python reader"),
        ]
    )
    page = f"""<!doctype html><html lang="ja"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title} | ShirokumaLH</title>
<style>
body{{margin:auto;padding:4vw;max-width:1120px;font:16px/1.65 system-ui;color:#143145;background:#f4f8fa}}
header{{letter-spacing:.14em;color:#146855;font-weight:700}}h1{{font-size:clamp(26px,4vw,42px);margin:.3em 0}}
section{{display:grid;grid-template-columns:repeat(auto-fit,minmax(235px,1fr));gap:20px;margin:24px 0}}
article{{padding:20px;background:white;border-top:3px solid #218776}}
strong{{display:block;font-size:30px;font-variant-numeric:tabular-nums}}
img,table{{width:100%;background:white;border-collapse:collapse}}td,th{{padding:10px;border-bottom:1px solid #dce7ed;text-align:right}}th:first-child{{text-align:left}}p{{color:#466176}}
</style>
<header>SHIROKUMALH　 /　 LOCAL BI</header>
<h1>{title}　{rows:,} 件</h1>
<p>区分別の件数と金額を DuckDB と照合済み。訂正・取消・遅着は模擬データです。</p>
<section><article>原表から集計<strong>{ms[0]:,.2f} ms</strong></article>
<article>事前集計を参照<strong>{ms[1]:,.2f} ms</strong></article>
<article>再起動後の画面表示<strong>{display:,} ms</strong></article></section>
<p>全行を含む範囲条件を毎回変えた場合は原表 {ms[2]:.2f} ms、事前集計 {ms[3]:.2f} ms。チャート API は初回を除く5回の中央値。画面表示は再起動後の1回です。</p>
<img alt="SQLエンジン復旧後のSupersetダッシュボード" src="data:image/png;base64,{image}">
<section><div><h2>更新中の読取り件数</h2><table><tr><th>利用者</th><th>旧版</th><th>新版</th></tr>{readers}</table></div>
<div><h2>プロセス別ピーク RSS</h2><table>{peaks}</table></div></section>
<p>更新中の参照と比較計測の間に約200 ms間隔で観測。dbt、Docker、ブラウザーのメモリは含みません。</p></html>"""
    target = out / (name + ".html")
    with tempfile.TemporaryDirectory(dir=out) as folder:
        path = Path(folder) / target.name
        path.write_text(page, encoding="utf-8")
        path.replace(target)
    print("PASS dashboard", target.resolve(), flush=True)
