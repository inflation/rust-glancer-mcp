"""Time the first caller hover after an in-place or atomic save in a disposable rust-analyzer tree."""

import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import subprocess
import tempfile
import time

from benchmark_sessions import launch, percentiles


def compare(args, tmp, stack, revision):
    checkout = tmp / "workspace"
    checkout.mkdir()
    archive = tmp / "workspace.tar"
    subprocess.run(
        ["git", "-C", args.workspace, "archive", revision, "-o", archive], check=True
    )
    subprocess.run(["tar", "-xf", archive, "-C", checkout], check=True)
    src = checkout / "crates/ide/src"
    with (src / "lib.rs").open("a") as file:
        file.write("\nmod bridge_edit_fixture;\n")
    provider = src / "bridge_edit_fixture.rs"
    provider.write_text("pub fn saved_type() -> u8 { 0 }\n")
    caller = src / "lib.rs"
    call = "fn bridge_edit_caller() { let _ = bridge_edit_fixture::saved_type(); }"
    with caller.open("a") as file:
        file.write(call + "\n")
    payload = dict(
        workspace=str(checkout),
        operation="hover",
        file=str(caller),
        line=len(caller.read_text().splitlines()),
        column=call.index("saved_type") + 2,
    )
    clients = {
        name: launch(getattr(args, name), args.engine, tmp / name, stack)
        for name in ("updated", "watch")
    }

    def hover(name, kind):
        reply = clients[name](payload)
        assert not reply.get("isError") and kind in str(
            reply["structuredContent"]["result"]
        ), reply

    for name in clients:
        hover(name, "u8")
    measurements = {}
    sequence = 0
    for mode in ("in_place", "atomic"):
        times = {name: [] for name in clients}
        refresh = {name: [] for name in clients}
        for i in range(args.pairs):
            kind = ("u16", "u32")[sequence % 2]
            sequence += 1
            path = provider if mode == "in_place" else provider.with_suffix(".tmp")
            path.write_text(f"pub fn saved_type() -> {kind} {{ 0 }}\n")
            if path != provider:
                path.replace(provider)
            for name in list(clients) if i % 2 == 0 else reversed(clients):
                start = time.perf_counter_ns()
                hover(name, kind)
                times[name].append((time.perf_counter_ns() - start) / 1e6)
                status = clients[name](
                    dict(workspace=str(checkout), operation="status")
                )
                refresh[name].append(
                    status["structuredContent"]["last_request"]["refresh_us"] / 1000
                )
        measurements[mode] = {
            name: {
                "ms": percentiles(times[name]),
                "refresh_ms": percentiles(refresh[name]),
                "samples_ms": times[name],
            }
            for name in clients
        }
    return measurements


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("updated", "watch", "engine", "workspace", "output"):
        parser.add_argument("--" + key, type=lambda v: Path(v).resolve(), required=True)
    parser.add_argument("--pairs", type=int, default=20)
    args = parser.parse_args()
    revision = subprocess.check_output(
        ["git", "-C", args.workspace, "rev-parse", "HEAD"], text=True
    ).strip()
    with tempfile.TemporaryDirectory(dir="/tmp") as temp, ExitStack() as stack:
        cases = compare(args, Path(temp), stack, revision)
    result = {
        "workspace_commit": revision,
        "pairs_per_case": args.pairs,
        "engine": subprocess.check_output(
            [args.engine, "--version"], text=True
        ).strip(),
        "cases": cases,
    }
    args.output.write_text(json.dumps(result, indent=2) + "\n")
