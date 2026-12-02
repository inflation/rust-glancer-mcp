"""Pair old/new MCP clients against one real, warmed rust-glancer host on Linux."""

import argparse
import contextlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from bridge_test_support import client


def benchmark(args, tmp):
    env = dict(
        os.environ,
        XDG_RUNTIME_DIR=str(tmp),
        CARGO_TARGET_DIR=str(tmp / "target"),
        CARGO_NET_OFFLINE="true",
        RUST_GLANCER_PATH=str(args.engine.resolve()),
        RUST_GLANCER_LOG="error",
    )
    root = args.workspace.resolve()
    member = root / "crates/ide"
    source = member / "src/lib.rs"
    marker = "RootDatabase::new(lru_capacity)"
    line, text = next(
        (n, s) for n, s in enumerate(source.read_text().splitlines(), 1) if marker in s
    )
    hover = dict(operation="hover", line=line, column=text.index(marker) + 3)
    host = subprocess.Popen([args.new, "--shared-server"], env=env)
    try:
        for _ in range(500):
            if list(tmp.glob("*/host.sock")):
                break
            time.sleep(0.01)
        # All compared clients should use the single host in this runtime.
        address = next(tmp.glob("*/host.sock"))
        old = args.old.stat()
        new = args.new.stat()
        prefix = f"codex-rust-glancer-{new.st_dev:x}-{new.st_ino:x}"
        suffix = (
            address.parent.name.removeprefix(prefix)
            if address.parent.name.startswith(prefix)
            else ""
        )
        old_id = f"{old.st_dev:x}-{old.st_ino:x}"
        for version in ("v2", "v3", "v4", "v5", old_id, old_id + suffix):
            legacy = tmp / ("codex-rust-glancer-" + version)
            if not legacy.exists():
                legacy.mkdir(mode=0o700)
                (legacy / "host.sock").symlink_to(address)
        samples = {}
        with contextlib.ExitStack() as stack:
            calls = {
                k: stack.enter_context(client(getattr(args, k), env))
                for k in ("old", "new")
            }
            for label, project in [("root", root), ("member", member)]:
                query = dict(
                    hover, workspace=str(project), file=str(source.relative_to(project))
                )
                for call in calls.values():
                    for _ in range(10):
                        reply = call(query)
                        if not reply.get("isError"):
                            break
                        assert "-32801" in str(reply), reply
                    reference = reply["structuredContent"]
                    assert "ide_db::RootDatabase" in str(reference)
                for op, payload in [
                    ("hover", query),
                    (
                        "capabilities",
                        dict(workspace=str(project), operation="capabilities"),
                    ),
                ]:
                    expected = calls["old"](payload)["structuredContent"]
                    row = {k: [] for k in calls}
                    for i in range(args.pairs):
                        for k in ("old", "new") if i % 2 == 0 else ("new", "old"):
                            start = time.perf_counter_ns()
                            reply = calls[k](payload)
                            row[k].append((time.perf_counter_ns() - start) / 1e6)
                            assert reply["structuredContent"] == expected
                    samples[label + "_" + op] = row
                if args.fresh_pairs:
                    payload = dict(workspace=str(project), operation="capabilities")
                    expected = calls["old"](payload)["structuredContent"]
                    row = {k: [] for k in calls}
                    for i in range(args.fresh_pairs):
                        for k in ("old", "new") if i % 2 == 0 else ("new", "old"):
                            with client(getattr(args, k), env) as fresh:
                                start = time.perf_counter_ns()
                                reply = fresh(payload)
                                row[k].append((time.perf_counter_ns() - start) / 1e6)
                                assert reply["structuredContent"] == expected
                    samples[label + "_first_capabilities"] = row
        return samples
    finally:
        host.terminate()
        host.wait(timeout=30)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    for arg in ("old", "new", "workspace", "engine", "output"):
        p.add_argument("--" + arg, required=True, type=Path)
    p.add_argument("--pairs", type=int, default=50)
    p.add_argument("--fresh-pairs", type=int, default=0)
    args = p.parse_args()
    with tempfile.TemporaryDirectory(dir="/tmp") as d:
        samples = benchmark(args, Path(d))
    medians = {
        case: {k: round(statistics.median(v), 3) for k, v in row.items()}
        for case, row in samples.items()
    }
    print(json.dumps(medians, indent=2))
    args.output.write_text(
        json.dumps({"medians_ms": medians, "samples_ms": samples}, indent=2) + "\n"
    )
