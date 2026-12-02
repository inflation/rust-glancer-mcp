"""Shared process helpers for integration tests and benchmarks."""

from concurrent.futures import ThreadPoolExecutor, TimeoutError as FutureTimeout
from contextlib import contextmanager
import json
import subprocess
import time


@contextmanager
def client(binary, env):
    proc = subprocess.Popen(
        [binary, "mcp"],
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
        encoding="utf-8",
    )

    worker = ThreadPoolExecutor(max_workers=1)

    def exchange(method, params):
        proc.stdin.write(
            json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)) + "\n"
        )
        proc.stdin.flush()
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError(f"MCP closed stdout during {method}")
        return json.loads(line)["result"]

    def rpc(method, params):
        try:
            return worker.submit(exchange, method, params).result(timeout=100)
        except FutureTimeout as exc:
            proc.kill()
            raise TimeoutError(f"MCP {method} timed out") from exc

    try:
        rpc(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "bridge-test", "version": "1"},
            },
        )
        proc.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        proc.stdin.flush()
        yield lambda args: rpc(
            "tools/call", {"name": "inspect_rust", "arguments": args}
        )
    finally:
        worker.shutdown(wait=True)
        try:
            proc.stdin.close()
        except BrokenPipeError:
            pass
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def wait_for_socket(runtime, *, excluding=None):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        for path in runtime.glob("*/host.sock"):
            if path != excluding:
                return path
        time.sleep(0.01)
    raise AssertionError(f"no shared host socket appeared under {runtime}")
