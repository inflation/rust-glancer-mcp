"""Unix integration test for Cargo resolution in a persistent MCP client."""

import contextlib
import json
import os
from pathlib import Path
from concurrent.futures import ThreadPoolExecutor, TimeoutError as FutureTimeout
import shlex
import shutil
import subprocess
import sys
import tempfile
import time


@contextlib.contextmanager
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
                "clientInfo": {"name": "lookup-test", "version": "1"},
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


def run(binary, tmp):
    root = tmp / "work"
    member = root / "crates/m"
    standalone = tmp / "standalone"
    dep = root / "implicit"
    for name, project in [("m", member), ("solo", standalone), ("dep", dep)]:
        (project / "src").mkdir(parents=True)
        (project / "Cargo.toml").write_text(
            f'[package]\nname="{name}"\nversion="0.1.0"\n'
        )
        (project / "src/lib.rs").write_text("pub fn test() {}\n")
    with (member / "Cargo.toml").open("a") as f:
        f.write('[dependencies]\ndep={path="../../implicit"}\n')
    manifest = root / "Cargo.toml"
    initial = '[workspace]\nmembers=["crates/*"]\nresolver="2"\n'
    manifest.write_text(initial)
    probe = tmp / "cargo"
    log = tmp / "locate.log"
    real = shutil.which("cargo")
    probe.write_text(
        '#!/bin/sh\nif [ "$1" = locate-project ]; then echo locate >> '
        + shlex.quote(str(log))
        + "; fi\nexec "
        + shlex.quote(real)
        + ' "$@"\n'
    )
    probe.chmod(0o755)
    log.touch()
    env = dict(
        os.environ,
        XDG_RUNTIME_DIR=str(tmp),
        RUST_GLANCER_PATH=str(Path(__file__).with_name("partial_engine.py").resolve()),
    )
    host = subprocess.Popen([binary, "--shared-server"], env=env)
    try:
        for _ in range(500):
            if any(tmp.glob("*/host.sock")):
                break
            time.sleep(0.01)
        with client(
            binary, dict(env, PATH=str(tmp) + os.pathsep + env["PATH"])
        ) as call:

            def check(project, expected_calls):
                n = len(log.read_text().splitlines())
                reply = call(dict(workspace=str(project), operation="capabilities"))
                assert len(log.read_text().splitlines()) - n == expected_calls, (
                    project,
                    reply,
                )
                cargo = subprocess.run(
                    [
                        real,
                        "locate-project",
                        "--workspace",
                        "--message-format",
                        "plain",
                    ],
                    cwd=project,
                    capture_output=True,
                    text=True,
                )
                if cargo.returncode:
                    assert reply["isError"], reply
                else:
                    assert (
                        reply["structuredContent"]["testRoot"]
                        == Path(cargo.stdout.strip()).parent.as_uri()
                    ), reply

            check(root, 1)
            check(root, 0)
            check(member, 1)
            check(member, 0)
            (member / "src/lib.rs").write_text("pub fn changed() {}\n")
            check(member, 0)
            replacement = root / "Cargo.toml.tmp"
            replacement.write_text(initial + "# atomic save\n")
            replacement.replace(manifest)
            check(member, 1)
            check(member, 0)
            manifest.write_text(initial)
            check(dep, 1)
            check(dep, 1)
            check(standalone, 1)
            check(standalone, 1)
            binary_member = root / "crates/binonly"
            (binary_member / "src/bin").mkdir(parents=True)
            (binary_member / "Cargo.toml").write_text(
                '[package]\nname="binonly"\nversion="0.1.0"\n'
            )
            target = binary_member / "src/bin/only.rs"
            target.write_text("fn main() {}")
            check(binary_member, 1)
            target.unlink()
            check(binary_member, 1)
            target.write_text("fn main() {}")
            check(binary_member, 1)
            outside = tmp / "external-member"
            (outside / "src").mkdir(parents=True)
            (outside / "src/lib.rs").write_text("pub fn hello() {}")
            virtual = tmp / "virtual"
            virtual.mkdir()
            (virtual / "Cargo.toml").write_text(
                '[workspace]\nmembers=["../external-member"]\n'
            )
            (outside / "Cargo.toml").write_text(
                '[package]\nname="outside"\nversion="0.1.0"\nworkspace="../virtual"\n'
            )
            for caller in (virtual, outside):
                reply = call(
                    dict(
                        workspace=str(caller),
                        operation="workspace_symbols",
                        query="cold",
                    )
                )
                assert not reply.get("isError"), reply
            transient = outside / "src/extra.rs"
            transient.write_text("pub fn extra() {}")
            reply = call(
                dict(
                    workspace=str(outside), operation="completion", file="src/extra.rs"
                )
            )
            assert not reply.get("isError"), reply
            transient.unlink()
            reply = call(
                dict(
                    workspace=str(virtual),
                    operation="workspace_symbols",
                    query="closed",
                )
            )
            assert reply["structuredContent"]["result"] == [
                {"name": transient.resolve().as_uri()}
            ], reply
            # A library can coexist with ambiguous inferred binaries.
            binaries = member / "src/bin"
            binaries.mkdir()
            (binaries / "sample.rs").write_text("fn main() {}")
            check(member, 1)
            check(member, 0)
            (binaries / "sample").mkdir()
            duplicate = binaries / "sample/main.rs"
            duplicate.write_text("fn main() {}")
            check(member, 1)
            check(member, 1)
            duplicate.unlink()
            # A previous matching snapshot may be reused after restoring the exact layout.
            reply = call(dict(workspace=str(member), operation="capabilities"))
            assert not reply.get("isError"), reply
            # Cargo considers an immediate .rs symlink even if its destination
            # is missing. It can conflict with an otherwise valid directory target.
            (binaries / "linked").mkdir()
            (binaries / "linked/main.rs").touch()
            check(member, 1)
            check(member, 0)
            dangling = binaries / "linked.rs"
            dangling.symlink_to(tmp / "missing-target")
            check(member, 1)
            check(member, 1)
            dangling.unlink()
            # Cargo parses the root package while resolving an explicitly listed member.
            original = manifest.read_text()
            (root / "src/bin/rootbin").mkdir(parents=True)
            (root / "src/lib.rs").touch()
            (root / "src/bin/rootbin.rs").touch()
            manifest.write_text(
                '[package]\nname="rootpkg"\nversion="0.1.0"\n' + original
            )
            check(member, 1)
            check(member, 0)
            root_duplicate = root / "src/bin/rootbin/main.rs"
            root_duplicate.touch()
            check(member, 1)
            check(member, 1)
            root_duplicate.unlink()
            manifest.write_text(original)
            # Change membership without changing either the byte length or mtime.
            stamp = manifest.stat()
            manifest.write_text(initial.replace("crates/*", "crates/q"))
            os.utime(manifest, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
            check(member, 1)
            manifest.write_text(initial)
            # A nearer workspace now owns the member.
            nested = root / "crates/Cargo.toml"
            nested.write_text('[workspace]\nmembers=["m"]\n')
            check(member, 1)
            check(member, 0)
            nested.unlink()
            check(member, 1)
            check(member, 0)
            # Changed Cargo configuration, then recovery after a failed resolution.
            config = member / ".cargo/config.toml"
            config.parent.mkdir()
            config.write_text("invalid TOML :\n")
            check(member, 1)
            config.write_text("[net]\noffline=true\n")
            check(member, 1)
            check(member, 0)
            member_manifest = member / "Cargo.toml"
            member_manifest.write_text(
                member_manifest.read_text().replace(
                    "[package]", '[package]\nworkspace="../.."'
                )
            )
            check(member, 1)
            check(member, 1)
    finally:
        host.terminate()
        host.wait(timeout=15)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as d:
        run(Path(sys.argv[1]).resolve(), Path(d))
    print(
        "Workspace resolution matched Cargo for cache hits, misses, edits and errors."
    )
