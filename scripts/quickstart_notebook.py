"""Execute in the demo environment while its isolated warehouse is alive."""

import json
import os
import sys
import tempfile
from pathlib import Path

import nbformat
from jupyter_client import KernelManager
from jupyter_client.kernelspec import KernelSpecManager
from nbclient import NotebookClient


def run_notebook(port, tlc):
    root = Path(__file__).resolve().parents[1]
    name = "tlc" if tlc else "sales"
    out = root / "target" / "demo-notebooks"
    if out.parent.is_symlink() or out.is_symlink():
        raise ValueError("Unexpected symlink in report path")
    out.mkdir(exist_ok=True, parents=True)
    report = out / f"{name}.ipynb"
    nb = nbformat.read(root / "samples/quickstart/analysis.ipynb", as_version=4)
    with tempfile.TemporaryDirectory() as tmp:
        spec = Path(tmp) / "lh402"
        spec.mkdir()
        (spec / "kernel.json").write_text(
            json.dumps(
                {
                    "argv": [
                        sys.executable,
                        "-B",
                        "-m",
                        "ipykernel_launcher",
                        "-f",
                        "{connection_file}",
                    ],
                    "display_name": "Quickstart",
                    "language": "python",
                }
            )
        )
        km = KernelManager(
            kernel_name="lh402",
            kernel_spec_manager=KernelSpecManager(kernel_dirs=[tmp]),
        )
        try:
            NotebookClient(nb, km=km, timeout=180).execute(
                cwd=str(root),
                env=dict(
                    os.environ,
                    PYTHONPATH=str(root / "scripts"),
                    IPYTHONDIR=str(Path(tmp) / "ipython"),
                    JUPYTER_RUNTIME_DIR=str(Path(tmp) / "runtime"),
                    JUPYTER_CONFIG_DIR=str(Path(tmp) / "config"),
                    JUPYTER_DATA_DIR=str(Path(tmp) / "data"),
                    DEMO_PORT=str(port),
                    DEMO_DATA=name,
                ),
            )
        finally:
            if km.has_kernel:
                km.shutdown_kernel(now=True)
    logs = "".join(
        o.text
        for c in nb.cells
        for o in c.get("outputs", [])
        if o.output_type == "stream" and o.name == "stdout"
    )
    print(logs, flush=True)
    for marker in (
        "PASS detail ",
        "PASS category ",
        "PASS boundary ",
        f"PASS frames {name}",
    ):
        if marker not in logs:
            raise ValueError(f"Missing notebook check: {marker}")
    with tempfile.TemporaryDirectory(dir=out) as tmp:
        path = Path(tmp) / report.name
        nbformat.write(nb, path)
        path.replace(report)
    print(f"Notebook: {report}", flush=True)
