"""Compare release hosts on a warm Cargo workspace and verify every timed reply."""

import argparse
from contextlib import ExitStack
import json
import math
import os
from pathlib import Path
from statistics import median
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from bridge_test_support import client


def percentiles(values):
    return {
        "p50": round(median(values), 3),
        "p95": round(sorted(values)[math.ceil(len(values) * 0.95) - 1], 3),
    }


def launch(
    binary, engine, runtime, stack, *, stderr=subprocess.DEVNULL, log_filter=None
):
    runtime.mkdir()
    # Keep the socket below Darwin's sockaddr_un limit even for long checkout
    # and output paths. The target directory remains specific to this run.
    sockets = Path(
        stack.enter_context(tempfile.TemporaryDirectory(dir="/tmp", prefix="rg"))
    )
    env = dict(
        os.environ,
        XDG_RUNTIME_DIR=str(sockets),
        RUST_GLANCER_PATH=str(engine),
        CARGO_TARGET_DIR=str(runtime / "target"),
        CARGO_NET_OFFLINE="true",
    )
    if log_filter is not None:
        env["RUST_GLANCER_LOG"] = log_filter
    host = subprocess.Popen([binary, "--shared-server"], env=env, stderr=stderr)

    def stop():
        host.terminate()
        host.wait(timeout=15)

    stack.callback(stop)
    for _ in range(500):
        if list(sockets.glob("*/host.sock")):
            break
        if host.poll() is not None:
            raise RuntimeError(f"{binary} exited during startup")
        time.sleep(0.01)
    else:
        raise TimeoutError(f"{binary} did not create its socket")
    return stack.enter_context(client(binary, env))


def compare(args, tmp, stack):
    names = ("baseline", "updated", "watch") if args.watch else ("baseline", "updated")
    calls = {
        name: launch(getattr(args, name), args.engine, tmp / name, stack)
        for name in names
    }
    root = args.workspace
    source = root / args.source
    marker = args.marker
    line, text = next(
        (i, t) for i, t in enumerate(source.read_text().splitlines(), 1) if marker in t
    )
    hover = dict(
        operation="hover",
        file=str(source),
        line=line,
        column=len(
            text[: text.index(marker) + marker.index(args.symbol)].encode("utf-16-le")
        )
        // 2
        + 1,
    )
    symbols = dict(operation="workspace_symbols", query=args.symbol)

    def query(name, payload, warmup=False):
        for _ in range(8 if warmup else 1):
            reply = calls[name](dict(workspace=str(root), **payload))
            if not reply.get("isError") or "(-32801)" not in str(reply):
                break
        assert not reply.get("isError"), reply
        return reply["structuredContent"]

    files = sorted(p for p in (root / args.source_root).rglob("*.rs") if p != source)
    report = {}
    for count in sorted({1, min(32, len(files) + 1)}):
        for name in calls:
            for path in files[: count - 1]:
                query(
                    name, dict(operation="folding_ranges", file=str(path)), warmup=True
                )
        for payload in (hover, symbols):
            expected = query("baseline", payload, warmup=True)
            assert args.symbol in str(expected), expected
            for name in calls:
                assert query(name, payload, warmup=True) == expected
            elapsed = {name: [] for name in calls}
            phases = {}
            for i in range(args.pairs):
                # Rotate the starting host and alternate direction.
                names = list(calls)
                offset = i % len(names)
                order = names[offset:] + names[:offset]
                for name in order if (i // len(names)) % 2 == 0 else reversed(order):
                    start = time.perf_counter_ns()
                    actual = query(name, payload)
                    elapsed[name].append((time.perf_counter_ns() - start) / 1e6)
                    assert actual == expected
                for name in calls:
                    metrics = query(name, dict(operation="status"))["last_request"]
                    assert metrics["operation"] == payload["operation"]
                    for k, v in metrics.items():
                        if k.endswith("_us"):
                            phases.setdefault((name, k), []).append(v / 1000)
            report[f"{count}_docs_{payload['operation']}"] = {
                "ms": {k: percentiles(v) for k, v in elapsed.items()},
                "phases_ms": {
                    name: {
                        k.removesuffix("_us"): percentiles(v)
                        for (host, k), v in phases.items()
                        if host == name
                    }
                    for name in calls
                },
                "samples_ms": elapsed,
            }
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("baseline", "updated", "workspace", "engine", "output"):
        parser.add_argument("--" + arg, required=True, type=lambda p: Path(p).resolve())
    parser.add_argument("--watch", type=lambda p: Path(p).resolve())
    parser.add_argument("--source", default="crates/ide/src/lib.rs")
    parser.add_argument("--source-root", default="crates/ide/src")
    parser.add_argument("--marker", default="RootDatabase::new(lru_capacity)")
    parser.add_argument("--symbol", default="RootDatabase")
    parser.add_argument("--pairs", type=int, default=50)
    args = parser.parse_args()

    def clean_revision():
        git = ["git", "-C", args.workspace]
        if subprocess.check_output([*git, "status", "--porcelain"]):
            raise RuntimeError(
                "Benchmark requires a clean workspace to identify the measured source"
            )
        return subprocess.check_output([*git, "rev-parse", "HEAD"], text=True).strip()

    revision = clean_revision()
    with tempfile.TemporaryDirectory(dir="/tmp") as temp, ExitStack() as stack:
        report = compare(args, Path(temp), stack)
    if clean_revision() != revision:
        raise RuntimeError("Workspace revision changed during benchmarking")
    result = {
        "workspace": args.workspace.name,
        "source": args.source,
        "source_root": args.source_root,
        "marker": args.marker,
        "symbol": args.symbol,
        "workspace_commit": revision,
        "engine": subprocess.check_output(
            [args.engine, "--version"], text=True
        ).strip(),
        "pairs_per_case": args.pairs,
        "cases": report,
    }
    args.output.write_text(json.dumps(result, indent=2) + "\n")
