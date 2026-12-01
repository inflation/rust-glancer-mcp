"""An already-connected MCP client follows an atomic Unix bridge upgrade."""

import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time

from workspace_lookup import client


def run(tmp, binary):
    installed = tmp / "rust-glancer-bridge"
    shutil.copy2(binary, installed)
    env = dict(os.environ, XDG_RUNTIME_DIR=str(tmp))
    old = subprocess.Popen([installed, "--shared-server"], env=env)
    new = None
    args = dict(
        operation="status",
        workspace=str(Path(__file__).resolve().parent / "fixture/project"),
    )
    try:
        with client(installed, env) as call:
            assert "structuredContent" in call(args)
            (address,) = tmp.glob("*/host.sock")
            replacement = tmp / "new"
            shutil.copy2(binary, replacement)
            replacement.replace(installed)
            new = subprocess.Popen([installed, "--shared-server"], env=env)
            for _ in range(500):
                if any(p != address for p in tmp.glob("*/host.sock")):
                    break
                time.sleep(0.01)
            assert new.poll() is None
            assert "structuredContent" in call(args)
            # Wake the old listener so the test needn't wait for its idle timer.
            if address.exists():
                with socket.socket(socket.AF_UNIX) as wake:
                    try:
                        wake.connect(str(address))
                    except (FileNotFoundError, ConnectionRefusedError):
                        pass
            assert old.wait(timeout=5) == 0
            assert not address.exists()
            assert "structuredContent" in call(args)
    finally:
        for host in (new, old):
            if host and host.poll() is None:
                host.terminate()
                host.wait(timeout=10)


def long_runtime_isolation(tmp, binary):
    project = Path(__file__).resolve().parent / "fixture/project"
    hosts = []
    try:
        for label in ["a", "b"]:
            runtime = tmp / (label * 100)
            runtime.mkdir()
            env = dict(
                os.environ,
                XDG_RUNTIME_DIR=str(runtime),
                RUST_GLANCER_PATH=str(project.parents[1] / "partial_engine.py"),
            )
            host = subprocess.Popen([binary, "--shared-server"], env=env)
            hosts.append(host)
            with client(binary, env) as call:
                status = call(dict(workspace=str(project), operation="status"))
                assert not status["structuredContent"]["running"], status
                assert "structuredContent" in call(
                    dict(workspace=str(project), operation="capabilities")
                )
            assert host.poll() is None
    finally:
        for host in hosts:
            if host.poll() is None:
                host.terminate()
                host.wait(timeout=10)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as directory:
        run(Path(directory), Path(sys.argv[1]).resolve())
        long_runtime_isolation(Path(directory), Path(sys.argv[1]).resolve())
    print("Persistent MCP client followed the replacement host.")
