"""Unix host-start, partial-provider, stale socket and shutdown regression test."""

import json
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

query = Path(sys.argv[1]).absolute()
fixture = Path(__file__).resolve().parent
with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
    env = dict(
        os.environ,
        XDG_RUNTIME_DIR=tmp,
        TEST_CONFIG_ACK=str(Path(tmp) / "configured"),
        RUST_GLANCER_PATH="./" + os.path.relpath(fixture / "partial_engine.py"),
    )

    def request(op, *args):
        return subprocess.run(
            [query, fixture / "fixture/project", op, *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=45,
        )

    request("status").check_returncode()
    address = next(Path(tmp).glob("*/host.sock"))

    def host_pid(endpoint=address):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            client.connect(str(endpoint))
            if sys.platform == "darwin":
                return client.getsockopt(0, 2)
            return struct.unpack(
                "3i", client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
            )[0]

    os.kill(host_pid(), signal.SIGTERM)
    for _ in range(200):
        if not address.exists():
            break
        time.sleep(0.025)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stale:
        stale.bind(str(address))
    ops = request("operations")
    ops.check_returncode()
    pid = host_pid()
    try:
        assert [op["name"] for op in json.loads(ops.stdout)["operations"]] == [
            "operations",
            "capabilities",
            "status",
            "type_definition",
            "workspace_symbols",
            "completion",
            "rename",
        ]
        for _ in range(100):
            if Path(env["TEST_CONFIG_ACK"]).exists():
                break
            time.sleep(0.02)
        assert Path(env["TEST_CONFIG_ACK"]).exists(), (
            "engine configuration stalled while idle"
        )
        assert json.loads(request("capabilities").stdout)["futureExampleProvider"][
            "experimental"
        ]
        # Two explicit engine selections in the same runtime must not share answers.
        alternative = Path(tmp) / "alternative"
        alternative.write_text(
            (fixture / "partial_engine.py")
            .read_text()
            .replace("futureExampleProvider", "alternativeProvider")
        )
        alternative.chmod(0o755)
        alt_env = dict(env, RUST_GLANCER_PATH=str(alternative))
        result = subprocess.run(
            [query, fixture / "fixture/project", "capabilities"],
            env=alt_env,
            capture_output=True,
            text=True,
            check=True,
            timeout=45,
        )
        (alt_address,) = (p for p in Path(tmp).glob("*/host.sock") if p != address)
        try:
            assert "alternativeProvider" in json.loads(result.stdout)
        finally:
            os.kill(host_pid(alt_address), signal.SIGTERM)
        for term in ["cold", "indexing", "reindex", "warm", "delayed-route"]:
            response = request("workspace_symbols", "--query", term)
            response.check_returncode()
            expected = [] if term == "warm" else [{"name": term}]
            assert json.loads(response.stdout)["result"] == expected
        for term, error in [
            ("still-indexing", "still indexing"),
            ("wrong-id", "invalid LSP response ID"),
        ]:
            response = request("workspace_symbols", "--query", term)
            assert response.returncode and error in response.stderr, response
        result = request("type_definition", "--file", "src/lib.rs")
        result.check_returncode()
        assert json.loads(result.stdout)["result"]["uri"].endswith("/src/lib.rs")
        for op in ["completion_resolve", "prepare_rename", "hover"]:
            args = (
                ("--item", "{}")
                if op == "completion_resolve"
                else ("--file", "src/lib.rs")
            )
            reply = request(op, *args)
            assert reply.returncode and "unavailable: missing" in reply.stderr, reply
    finally:
        os.kill(pid, signal.SIGTERM)
        for _ in range(100):
            if not address.exists():
                break
            time.sleep(0.05)
        assert not address.exists()
print("Stale socket recovery, live discovery, disabled providers and shutdown passed.")
