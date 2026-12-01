"""Linux A/B experiment. Both servers receive identical calls from the installed MCP binary."""

import argparse
import json
import math
import os
from pathlib import Path
import select
import shutil
import socket
import statistics
import struct
import subprocess
import tempfile
import time


def memory(pid):
    # Sum the persistent host tree only. PSS apportions shared pages.
    rows = subprocess.check_output(["ps", "-e", "-o", "pid=,ppid="], text=True)
    children = {}
    for line in rows.splitlines():
        child, parent = map(int, line.split())
        children.setdefault(parent, []).append(child)
    pending = [pid]
    total = {"Rss": 0, "Pss": 0}
    count = 0
    while pending:
        process = pending.pop()
        pending.extend(children.get(process, []))
        fields = Path(f"/proc/{process}/smaps_rollup").read_text().splitlines()
        count += 1
        for line in fields:
            key, _, value = line.partition(":")
            if key in total:
                total[key] += int(value.split()[0])
    return {
        "processes": count,
        **{key + "_MiB": round(kib / 1024, 1) for key, kib in total.items()},
    }


def timings(values):
    ordered = sorted(values)
    return {
        "n": len(values),
        "median_ms": round(statistics.median(values), 3),
        "p95_ms": round(ordered[math.ceil(0.95 * len(values)) - 1], 3),
    }


def trial(binary, mcp_command, root, runtime, original, samples, rust_analyzer=False):
    runtime.mkdir()
    source = root / (
        "crates/ide/src/lib.rs" if rust_analyzer else "crates/app/src/lib.rs"
    )

    def edit(name, typ):
        if rust_analyzer:
            text = original
            if name == after:
                # Shift the call site and add a searchable item in a disposable checkout.
                text = (
                    "// saved edit in benchmark copy\n"
                    + text
                    + "\npub struct RootDatabaseBenchmarkEdit;\n"
                )
            source.write_text(text)
            for number, line in enumerate(text.splitlines(), 1):
                if "AnalysisHost { db: RootDatabase::new(lru_capacity) }" in line:
                    col = (
                        1
                        + len(
                            line[: line.index("RootDatabase") + 2].encode("utf-16-le")
                        )
                        // 2
                    )
                    return {
                        "operation": "hover",
                        "file": str(source),
                        "line": number,
                        "column": col,
                    }
            raise AssertionError("RootDatabase call site missing")
        call = f'pub fn exercise_probe() -> {typ} {{ let _ = "😀"; {name}() }}'
        text = original + f"\npub fn {name}() -> {typ} {{ 42 }}\n" + call + "\n"
        source.write_text(text)
        col = 1 + len(call[: call.index(name) + 2].encode("utf-16-le")) // 2
        return {
            "operation": "hover",
            "file": str(source),
            "line": len(text.splitlines()),
            "column": col,
        }

    before, after = "bridge_exp_before", "bridge_exp_after"
    if rust_analyzer:
        before, after = "RootDatabase", "RootDatabaseBenchmarkEdit"
    hover = edit(before, "u32")
    symbols = {
        "operation": "workspace_symbols",
        "query": "RootDatabase" if rust_analyzer else "bridge_exp_",
    }
    env = dict(
        os.environ,
        XDG_RUNTIME_DIR=str(runtime),
        CARGO_TARGET_DIR=str(runtime / "target"),
        RUST_GLANCER_LOG="error",
    )
    address = runtime / "codex-rust-glancer-v5/host.sock"
    host = subprocess.Popen([binary, "--shared-server"], env=env)
    client = None
    answers = {}
    measurements = {}

    def frame(args):
        data = json.dumps(dict(workspace=str(root), **args)).encode()
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(120)
            sock.connect(str(address))
            sock.sendall(struct.pack("<I", len(data)) + data)
            with sock.makefile("rb") as f:
                (size,) = struct.unpack("<I", f.read(4))
                reply = json.loads(f.read(size))
        if "error" in reply:
            raise RuntimeError(reply["error"])
        return reply["result"]["result"]

    def rpc(method, params):
        client.stdin.write(
            json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)) + "\n"
        )
        client.stdin.flush()
        if not select.select([client.stdout], [], [], 300)[0]:
            raise TimeoutError(method)
        return json.loads(client.stdout.readline())["result"]

    def mcp(args):
        reply = rpc(
            "tools/call",
            dict(name="inspect_rust", arguments=dict(workspace=str(root), **args)),
        )
        if reply.get("isError"):
            raise RuntimeError(reply["content"])
        return reply["structuredContent"]["result"]

    def visible(expected, gone):
        start = time.perf_counter()
        while True:
            hits = mcp(symbols)
            names = {s["name"] for s in hits}
            if expected in names and (
                gone not in names or (rust_analyzer and expected == after)
            ):
                return hits, round(1000 * (time.perf_counter() - start), 2)
            if time.perf_counter() - start > 15:
                raise AssertionError((expected, names))
            time.sleep(0.05)

    try:
        for _ in range(500):
            if host.poll() is not None:
                raise RuntimeError(f"host exited {host.returncode}")
            address = next(runtime.glob("codex-rust-glancer-*/host.sock"), address)
            if address.exists():
                break
            time.sleep(0.01)
        else:
            raise TimeoutError("socket startup")
        client_env = env.copy()
        client_env.pop(
            "RUST_GLANCER_PATH", None
        )  # Frame routing selects the trial engine.
        client = subprocess.Popen(
            [mcp_command],
            env=client_env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        rpc(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "experiment", "version": "1"},
            },
        )
        # The installed MCP launcher may exec a different binary from either
        # host under comparison. Route its build-specific socket to this trial.
        executable = Path(f"/proc/{client.pid}/exe").resolve()
        with tempfile.TemporaryDirectory(dir="/tmp", prefix="rg-id-") as probe_dir:
            probe = subprocess.Popen(
                [executable, "--shared-server"],
                env=dict(client_env, XDG_RUNTIME_DIR=probe_dir),
            )
            try:
                for _ in range(500):
                    endpoint = next(Path(probe_dir).glob("*/host.sock"), None)
                    if endpoint is not None:
                        break
                    if probe.poll() is not None:
                        raise RuntimeError("socket discovery host exited")
                    time.sleep(0.01)
                else:
                    raise TimeoutError("client socket discovery")
                directory = runtime / endpoint.parent.name
                if directory != address.parent:
                    directory.mkdir(mode=0o700, exist_ok=True)
                    (directory / "host.sock").symlink_to(address)
            finally:
                probe.terminate()
                probe.wait(timeout=15)
        client.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        client.stdin.flush()
        for phase, expected, gone, typ in [
            ("before", before, after, "u32"),
            ("after", after, before, "u64"),
        ]:
            if phase == "after":
                hover = edit(after, typ)
                # Ask for symbols first, before touching the edited file through hover.
                start = time.perf_counter()
                first = mcp(symbols)
                measurements["first_symbols_after_save"] = [s["name"] for s in first]
                measurements["first_symbols_after_save_ms"] = round(
                    1000 * (time.perf_counter() - start), 2
                )
            start = time.perf_counter()
            retries = 0
            while True:
                try:
                    h = mcp(hover)
                    break
                except RuntimeError as exc:
                    if not (
                        rust_analyzer
                        and phase == "before"
                        and "-32801" in str(exc)
                        and time.perf_counter() - start < 300
                    ):
                        raise
                    retries += 1
                    time.sleep(0.1)
            if phase == "before":
                measurements["cold_hover_client_retries"] = retries
            if phase == "before":
                measurements["first_hover_ms"] = round(
                    1000 * (time.perf_counter() - start), 2
                )
            answers[phase + "_symbols"], _ = visible(expected, gone)
            if rust_analyzer:
                assert "RootDatabase" in json.dumps(h), h
                assert any(
                    s["name"] == "RootDatabase"
                    and "crates/ide-db/src/lib.rs" in s["location"]["uri"]
                    for s in answers[phase + "_symbols"]
                ), answers[phase + "_symbols"]
            else:
                assert expected in json.dumps(h) and typ in json.dumps(h), h
            answers[phase + "_hover"] = h
            for route, call in [("host", frame), ("mcp", mcp)]:
                for op, args, wanted in [
                    ("hover", hover, h),
                    ("symbols", symbols, answers[phase + "_symbols"]),
                ]:
                    times = measurements.setdefault(route + "_" + op, [])
                    for _ in range(samples):
                        start = time.perf_counter_ns()
                        value = call(args)
                        times.append((time.perf_counter_ns() - start) / 1e6)
                        assert value == wanted, (op, value, wanted)
        time.sleep(0.5)
        measurements["memory"] = memory(host.pid)
        return answers, measurements
    finally:
        if client:
            client.stdin.close()
            try:
                client.wait(timeout=3)
            except subprocess.TimeoutExpired:
                client.kill()
                client.wait()
        host.terminate()
        try:
            host.wait(timeout=15)
        except subprocess.TimeoutExpired:
            host.kill()
            host.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["upstream", "direct", "baseline", "mcp", "output"]:
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--samples", type=int, default=20)
    parser.add_argument(
        "--rust-analyzer", type=Path, help="local checkout of aaddfb73 to benchmark"
    )
    args = parser.parse_args()
    rows = {"lsp": [], "direct": []}
    reference = None
    with tempfile.TemporaryDirectory(prefix="rg-ab-", dir="/tmp") as tmp:
        root = Path(tmp) / "work"
        if args.rust_analyzer:
            subprocess.run(
                ["git", "clone", "-q", "--no-hardlinks", args.rust_analyzer, root],
                check=True,
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    root,
                    "checkout",
                    "-q",
                    "--detach",
                    "aaddfb73fd95f2c0bf001b474dca91ae28bcce3a",
                ],
                check=True,
            )
        else:
            shutil.copytree(args.upstream / "test_targets/moderate_workspace", root)
        original = (
            root
            / (
                "crates/ide/src/lib.rs"
                if args.rust_analyzer
                else "crates/app/src/lib.rs"
            )
        ).read_text()
        for i, backend in enumerate(["lsp", "direct", "direct", "lsp"]):
            answers, row = trial(
                args.baseline if backend == "lsp" else args.direct,
                args.mcp,
                root,
                Path(tmp) / str(i),
                original,
                args.samples,
                bool(args.rust_analyzer),
            )
            if reference is None:
                reference = answers
            assert answers == reference, (
                backend,
                [k for k, v in answers.items() if reference[k] != v],
            )
            rows[backend].append(row)
            print(
                backend,
                row["memory"],
                "first hover (ms)",
                row["first_hover_ms"],
                flush=True,
            )
        locate = []
        for _ in range(30):
            start = time.perf_counter_ns()
            subprocess.run(
                ["cargo", "locate-project", "--workspace", "--message-format", "plain"],
                cwd=root,
                stdout=subprocess.DEVNULL,
                check=True,
            )
            locate.append((time.perf_counter_ns() - start) / 1e6)
    summary = {"cargo_locate_project": timings(locate)}
    for backend, runs in rows.items():
        summary[backend] = {
            key: timings([v for row in runs for v in row[key]])
            for key in ("host_hover", "host_symbols", "mcp_hover", "mcp_symbols")
        }
        summary[backend]["runs"] = [
            {
                k: v
                for k, v in r.items()
                if k not in ("host_hover", "host_symbols", "mcp_hover", "mcp_symbols")
            }
            for r in runs
        ]
    # Equality above used complete, unmodified JSON. Replace the temporary root
    # only in the saved report so the paired responses are readable afterwards.
    parity = json.loads(
        json.dumps(reference).replace(root.as_uri(), "file:///WORKSPACE")
    )
    args.output.write_text(
        json.dumps(
            {"summary": summary, "verified_responses": parity, "samples": rows},
            indent=2,
        )
        + "\n"
    )
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
