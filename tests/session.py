"""Linux/macOS integration tests for independent status, cancellation and deadlines."""

import json
import os
from pathlib import Path
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent


def wait(check):
    end = time.monotonic() + 5
    while time.monotonic() < end:
        if check():
            return
        time.sleep(0.02)
    raise AssertionError("timed out waiting for " + repr(check))


def raw_request(address, args):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(5)
        sock.connect(str(address))
        data = json.dumps(args).encode()
        sock.sendall(struct.pack("<I", len(data)) + data)
        with sock.makefile("rb") as f:
            (size,) = struct.unpack("<I", f.read(4))
            return json.loads(f.read(size))


def run(binary, tmp):
    project = tmp / "workspace"
    (project / "src").mkdir(parents=True)
    (project / "Cargo.toml").write_text(
        '[package]\nname="test_session"\nversion="0.1.0"\n[workspace]\n'
    )
    (project / "src/lib.rs").write_text("pub fn main() {}")
    cargo = shutil.which("cargo")
    subprocess.run([cargo, "generate-lockfile", "--offline"], cwd=project, check=True)
    shim = tmp / "cargo"
    shim.write_text(f"""#!/usr/bin/env python3
import os, sys, time
from pathlib import Path
root = Path(__file__).parent
if sys.argv[1] == "metadata":
    with (root/"metadata_calls").open("a") as f: print(" ".join(sys.argv[1:]),file=f)
flag = root/"stall_cargo"
if flag.exists() and flag.read_text() == sys.argv[1]:
    (root/"cargo_pid").write_text(str(os.getpid()))
    time.sleep(60)
os.execv({cargo!r}, [{cargo!r}, *sys.argv[1:]])
""")
    shim.chmod(0o755)
    env = dict(
        os.environ,
        XDG_RUNTIME_DIR=str(tmp),
        RUST_GLANCER_PATH=str(HERE / "partial_engine.py"),
        PATH=str(tmp) + os.pathsep + os.environ["PATH"],
    )
    host = subprocess.Popen([binary, "--shared-server"], env=env)
    proc = subprocess.Popen(
        [binary, "mcp"],
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )

    def write(msg):
        proc.stdin.write(json.dumps(dict(jsonrpc="2.0", **msg)) + "\n")
        proc.stdin.flush()

    def read(ident):
        assert select.select([proc.stdout], [], [], 5)[0], ident
        ans = json.loads(proc.stdout.readline())
        assert ans["id"] == ident, ans
        return ans

    def send(ident, op, **args):
        write(
            dict(
                id=ident,
                method="tools/call",
                params=dict(
                    name="inspect_rust",
                    arguments=dict(workspace=str(project), operation=op, **args),
                ),
            )
        )

    def cancel(ident):
        write(
            dict(
                method="notifications/cancelled",
                params={"requestId": ident, "reason": "test"},
            )
        )

    def status():
        return raw_request(address, dict(workspace=str(project), operation="status"))[
            "result"
        ]

    try:
        wait(lambda: any(tmp.glob("*/host.sock")))
        address = next(tmp.glob("*/host.sock"))
        write(
            dict(
                id=1,
                method="initialize",
                params={
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "session-test", "version": "1"},
                },
            )
        )
        read(1)
        write(dict(method="notifications/initialized"))
        send(2, "status")
        cold = read(2)["result"]["structuredContent"]
        assert (
            cold["workspace"] == str(project)
            and not cold["running"]
            and cold["indexing"] is None
        )
        send(90, "rename", file="src/lib.rs")
        assert "new_name required" in str(read(90)["result"])
        assert not status()["running"]
        send(3, "workspace_symbols", query="stall")
        wait(lambda: (status()["indexing"] or {}).get("quiescent") is False)
        assert len((tmp / "metadata_calls").read_text().splitlines()) == 2
        send(7, "status")
        assert read(7)["result"]["structuredContent"]["running"]
        send(4, "capabilities")
        wait(lambda: status()["queued"] == 1)
        cancel(4)
        wait(lambda: status()["queued"] == 0)
        cancel(3)
        wait(lambda: not status()["running"])
        send(5, "capabilities")
        assert "workspaceSymbolProvider" in read(5)["result"]["structuredContent"]
        last = status()["last_request"]
        assert last["ok"] and all(
            last[k] >= 0 for k in ("queue_us", "cargo_us", "refresh_us", "upstream_us")
        )
        send(9, "workspace_symbols", query="cold")
        assert not read(9)["result"].get("isError")
        last = status()["last_request"]
        assert 50_000 <= last["retry_wait_us"] < 900_000, last
        assert last["total_us"] >= last["retry_wait_us"], last
        target = tmp / "external.rs"
        target.write_text("pub struct Before;")
        alias = project / "src/alias.rs"
        alias.symlink_to(target)
        send(20, "completion", file=str(alias))
        assert not read(20)["result"].get("isError")
        target.write_text("pub struct After;")
        send(21, "workspace_symbols", query="opened")
        opened = read(21)["result"]["structuredContent"]["result"]
        assert {"name": target.as_uri()} in opened and {
            "name": alias.as_uri()
        } not in opened, opened
        fifo = project / "src/pipe.rs"
        os.mkfifo(fifo)
        reply = raw_request(
            address,
            dict(workspace=str(project), operation="completion", file=str(fifo)),
        )
        assert str(fifo) in reply["error"] and "regular file" in reply["error"], reply
        assert status()["running"]
        fifo.unlink()

        def expiring():
            return raw_request(
                address,
                dict(
                    workspace=str(project),
                    operation="workspace_symbols",
                    query="stall",
                    _expires=int(time.time() * 1000) + 300,
                ),
            )

        assert "deadline" in expiring()["error"]
        assert not status()["running"]
        (tmp / "stall_cargo").write_text("metadata")
        assert "deadline" in expiring()["error"]
        pid = int((tmp / "cargo_pid").read_text())

        def gone():
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return True
            return False

        wait(gone)
        (tmp / "stall_cargo").unlink()
        # Fill the engine stdin pipe while its process is alive but has stopped reading.
        marker = project / ".pause_lsp_input"
        marker.touch()
        large = project / "src/large.rs"
        large.write_text("// file contents\n" * 65536)
        ans = raw_request(
            address,
            dict(
                workspace=str(project),
                operation="completion",
                file=str(large),
                _expires=int(time.time() * 1000) + 350,
            ),
        )
        assert "deadline" in ans["error"] and not status()["running"], ans
        marker.unlink()
        malformed = project / ".invalid_capabilities"
        malformed.touch()
        send(22, "capabilities")
        assert "invalid capabilities" in str(read(22)["result"])
        malformed.unlink()
        closed = project / ".close_lsp_output"
        closed.touch()
        send(23, "capabilities")
        read(23)
        wait(lambda: not status()["running"])
        closed.unlink()
        send(6, "capabilities")
        assert not read(6)["result"].get("isError")
        assert status()["running"], "capability discovery reused a disconnected engine"
        # Cancel before IPC, while the MCP client is resolving a new directory.
        second = tmp / "second"
        shutil.copytree(project, second)
        (tmp / "cargo_pid").unlink()
        (tmp / "stall_cargo").write_text("locate-project")
        write(
            dict(
                id=8,
                method="tools/call",
                params=dict(
                    name="inspect_rust",
                    arguments=dict(workspace=str(second), operation="status"),
                ),
            )
        )
        wait((tmp / "cargo_pid").is_file)
        pid = int((tmp / "cargo_pid").read_text())
        cancel(8)
        wait(gone)
        (tmp / "stall_cargo").unlink()
        print(
            "Cold and stalled status, queue cancellation, provider recovery, blocked writes and Cargo deadlines/cancellation passed."
        )
    finally:
        proc.stdin.close()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        finally:
            host.terminate()
            host.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as d:
        run(Path(sys.argv[1]).resolve(), Path(d).resolve())
