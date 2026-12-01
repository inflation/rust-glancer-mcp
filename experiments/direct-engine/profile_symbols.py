"""Paired Linux diagnostic for the rust-analyzer workspace-symbol benchmark."""

import argparse
import contextlib
import itertools
import json
import os
from pathlib import Path
import random
import socket
import statistics
import struct
import subprocess
import tempfile
import time

from compare import timings


def call(address, payload):
    data = json.dumps(payload).encode()
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(300)
        sock.connect(str(address))
        sock.sendall(struct.pack("<I", len(data)) + data)
        with sock.makefile("rb") as f:
            (size,) = struct.unpack("<I", f.read(4))
            reply = json.loads(f.read(size))
    if "error" in reply:
        raise RuntimeError(reply["error"])
    return reply["result"]["result"]


@contextlib.contextmanager
def host(binary, directory):
    directory.mkdir()
    env = dict(
        os.environ,
        XDG_RUNTIME_DIR=str(directory),
        CARGO_TARGET_DIR=str(directory / "target"),
        RUST_GLANCER_LOG="error",
        CARGO_NET_OFFLINE="true",
    )
    proc = subprocess.Popen([binary, "--shared-server"], env=env)
    address = directory / "codex-rust-glancer-v5/host.sock"
    try:
        for _ in range(500):
            if proc.poll() is not None:
                raise RuntimeError(f"{binary} exited: {proc.returncode}")
            address = next(directory.glob("codex-rust-glancer-*/host.sock"), address)
            if address.exists():
                break
            time.sleep(0.01)
        else:
            raise TimeoutError("socket startup")
        yield address
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def run(args):
    root = args.workspace.resolve()
    source = root / "crates/ide/src/lib.rs"
    marker = "RootDatabase::new(lru_capacity)"
    line, text = next(
        (n, text)
        for n, text in enumerate(source.read_text().splitlines(), 1)
        if marker in text
    )
    hover = dict(
        workspace=str(root),
        operation="hover",
        file=str(source),
        line=line,
        column=text.index(marker) + 3,
    )
    symbols = dict(
        workspace=str(root), operation="workspace_symbols", query="RootDatabase"
    )
    binaries = {key: getattr(args, key).resolve() for key in ("lsp", "release", "dist")}
    records = []
    reference = None
    for launch in range(2):
        order = list(binaries) if launch == 0 else list(reversed(binaries))
        with (
            tempfile.TemporaryDirectory(dir="/tmp", prefix="rg-pair-") as tmp,
            contextlib.ExitStack() as stack,
        ):
            addresses = {}
            for key in order:
                address = stack.enter_context(host(binaries[key], Path(tmp) / key))
                addresses[key] = address
                deadline = time.monotonic() + 300
                while True:
                    try:
                        h = call(address, hover)
                        break
                    except RuntimeError as e:
                        if "-32801" not in str(e) or time.monotonic() > deadline:
                            raise
                assert "ide_db::RootDatabase" in json.dumps(h), h
                result = call(address, symbols)
                assert any(s["name"] == "RootDatabase" for s in result), result
                if reference is None:
                    reference = result
                assert result == reference
            for _ in range(3):
                for key in order:
                    assert call(addresses[key], symbols) == reference
            # All six orders appear equally often. Run just one query at a time.
            orders = list(itertools.permutations(order)) * 6
            random.Random(309 + launch).shuffle(orders)
            group = []
            for keys in orders:
                row = {}
                for key in keys:
                    start = time.perf_counter_ns()
                    result = call(addresses[key], symbols)
                    row[key] = (time.perf_counter_ns() - start) / 1e6
                    assert result == reference
                group.append(row)
            records.extend(group)
            print(
                "launch",
                launch + 1,
                {key: timings([r[key] for r in group]) for key in order},
                flush=True,
            )
    summary = {key: timings([row[key] for row in records]) for key in binaries}
    contrasts = {
        f"{a}_minus_{b}_median_ms": round(
            statistics.median(row[a] - row[b] for row in records), 3
        )
        for a, b in [("release", "dist"), ("release", "lsp"), ("dist", "lsp")]
    }
    args.output.write_text(
        json.dumps(
            {"summary": summary, "paired": contrasts, "rounds": records}, indent=2
        )
        + "\n"
    )
    print(summary, contrasts, flush=True)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    for flag in ("workspace", "lsp", "release", "dist", "output"):
        p.add_argument("--" + flag, type=Path, required=True)
    run(p.parse_args())
