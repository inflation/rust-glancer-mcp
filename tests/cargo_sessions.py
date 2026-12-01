"""Exercise Cargo graph sampling and client environment isolation against a private host."""

from contextlib import ExitStack
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

from workspace_lookup import client


def run(binary, tmp, stack):
    root = tmp / "app"
    owner = tmp / "external"
    dep = owner / "dep"
    for directory in [root, dep]:
        (directory / "src").mkdir(parents=True)
        (directory / "src/lib.rs").touch()
    inherited = owner / "Cargo.toml"
    inherited.write_text(
        '[workspace]\nmembers=["dep"]\n[workspace.package]\nedition="2021"\n'
    )
    (dep / "Cargo.toml").write_text(
        '[package]\nname="dep"\nversion="0.1.0"\nedition.workspace=true\n'
    )
    (root / "Cargo.toml").write_text(
        '[package]\nname="app"\nversion="0.1.0"\n[workspace]\n[dependencies]\ndep={path="../external/dep"}\n'
    )
    env = dict(
        os.environ,
        XDG_RUNTIME_DIR=str(tmp),
        RUST_GLANCER_PATH=str(Path(__file__).with_name("partial_engine.py").resolve()),
    )
    host = subprocess.Popen([binary, "--shared-server"], env=env)

    def stop():
        host.terminate()
        host.wait(timeout=10)

    stack.callback(stop)
    for _ in range(500):
        if any(tmp.glob("*/host.sock")):
            break
        time.sleep(0.01)

    def connect(**settings):
        call = stack.enter_context(client(binary, dict(env, **settings)))
        return lambda op, **args: call(dict(workspace=str(root), operation=op, **args))

    def content(reply):
        assert not reply.get("isError"), reply
        return reply["structuredContent"]

    first = connect(CARGO_TARGET_DIR=str(tmp / "t1"))
    second = connect(CARGO_TARGET_DIR=str(tmp / "t2"))
    one = content(first("capabilities"))
    two = content(second("capabilities"))
    assert one["testPid"] != two["testPid"]
    assert [one["testTarget"], two["testTarget"]] == [str(tmp / "t1"), str(tmp / "t2")]
    content(first("completion", file=str(dep / "src/lib.rs")))
    dep_manifest = dep / "Cargo.toml"
    with dep_manifest.open("a") as f:
        f.write('[lib]\npath="code"\n')
    (dep / "code").write_text("pub struct Dependency;")
    content(first("completion", file=str(dep / "code")))
    assert not (root / "Cargo.lock").exists()

    transitive = tmp / "transitive"
    (transitive / "src").mkdir(parents=True)
    (transitive / "Cargo.toml").write_text(
        '[package]\nname="transitive"\nversion="0.1.0"\n[workspace]\n'
    )
    (transitive / "src/lib.rs").write_text("mod child;")
    (transitive / "src/child.rs").write_text("pub struct Child;")
    with dep_manifest.open("a") as file:
        file.write('[dependencies]\ntransitive={path="../../transitive"}\n')
    content(first("completion", file=str(transitive / "src/child.rs")))
    assert not (root / "Cargo.lock").exists()

    subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=root, check=True)

    def pid():
        content(first("completion", file="src/lib.rs"))
        return content(first("capabilities"))["testPid"]

    before = pid()
    isolated = root / "fixtures/independent"
    isolated.mkdir(parents=True)
    (isolated / "Cargo.toml").write_text("[workspace]")
    assert pid() == before
    tag = root / "src/target/CACHEDIR.TAG"
    tag.parent.mkdir()
    tag.write_text("first unrecognized signature")
    pid_before_edit = pid()
    tag.write_text("second unrecognized signature")
    assert pid() == pid_before_edit
    before = pid_before_edit
    inherited.write_text(inherited.read_text().replace("2021", "2024"))
    assert content(first("capabilities"))["testPid"] != before
    source = root / "src/lib.rs"
    content(first("completion", file=str(source)))
    source.write_bytes(b"\xff")
    closed = content(first("workspace_symbols", query="closed"))["result"]
    assert {"name": source.as_uri()} in closed, closed
    assert first("completion", file=str(source)).get("isError")
    source.write_text("pub fn repaired() {}")
    content(first("completion", file=str(source)))
    (root / ".invalid_response").touch()
    reply = first("completion", file="src/lib.rs")
    assert reply.get("isError") and "exactly one" in str(reply), reply
    (root / ".invalid_response").unlink()

    # Change the manifest after Cargo reads it but before the host receives metadata.
    real = shutil.which("cargo")
    marker = tmp / "switch-targets"
    marker.touch()
    (tmp / "old").mkdir()
    (tmp / "new").mkdir()
    for name in ["old", "new"]:
        (tmp / name / "lib.rs").touch()
    manifest = root / "Cargo.toml"
    manifest.write_text(manifest.read_text() + '[lib]\npath="../old/lib.rs"\n')
    shim = tmp / "cargo"
    shim.write_text(f"""#!/usr/bin/env python3
import os, subprocess, sys
from pathlib import Path
flag = Path({str(marker)!r})
if sys.argv[1] == "metadata" and flag.exists():
    result = subprocess.run([{real!r},*sys.argv[1:]],capture_output=True)
    if result.returncode == 0:
        manifest = Path("Cargo.toml")
        manifest.write_text(manifest.read_text().replace("../old/lib.rs","../new/lib.rs"))
        flag.unlink()
    sys.stdout.buffer.write(result.stdout)
    sys.exit(result.returncode)
os.execv({real!r}, [{real!r},*sys.argv[1:]])
""")
    shim.chmod(0o755)
    race = connect(PATH=str(tmp) + os.pathsep + env["PATH"])
    content(race("completion", file=str(tmp / "new/lib.rs")))
    assert not marker.exists()
    cargo_home = root / "unrelated-cargo-home"
    foreign = cargo_home / "registry/src/local/unrelated/src/lib.rs"
    foreign.parent.mkdir(parents=True)
    foreign.touch()
    rejected = connect(CARGO_HOME=str(cargo_home))("completion", file=str(foreign))
    assert rejected.get("isError") and "outside workspace" in str(rejected), rejected
    assert race("completion", file=str(tmp / "old/lib.rs")).get("isError")

    blocked = tmp / "metadata-disabled"
    shim.write_text(
        shim.read_text().replace(
            'if sys.argv[1] == "metadata" and flag.exists():',
            f'if sys.argv[1] == "metadata" and Path({str(blocked)!r}).exists(): sys.exit(1)\n'
            'if sys.argv[1] == "metadata" and flag.exists():',
        )
    )
    blocked.touch()
    recovering = connect(
        PATH=str(tmp) + os.pathsep + env["PATH"], CARGO_TARGET_DIR=str(tmp / "recover")
    )
    content(recovering("capabilities"))
    assert recovering("completion", file=str(tmp / "new/lib.rs")).get("isError")
    blocked.unlink()
    content(recovering("completion", file=str(tmp / "new/lib.rs")))

    repo = tmp / "cached-dep"
    nested = repo / "examples/independent"
    nested.mkdir(parents=True)
    (repo / "Cargo.toml").write_text(
        '[package]\nname="cached"\nversion="0.1.0"\n[lib]\npath="code"\n'
    )
    (repo / "code").write_text("pub struct Cached;")
    (nested / "Cargo.toml").write_text("[workspace]\n")
    (nested / "unused.rs").touch()
    subprocess.run(["git", "init", "-q", repo], check=True)
    subprocess.run(["git", "-C", repo, "add", "."], check=True)
    subprocess.run(
        [
            "git",
            "-C",
            repo,
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
        check=True,
    )
    with manifest.open("a") as file:
        file.write(f'[dependencies.cached]\ngit="{repo.as_uri()}"\n')
    home = tmp / "cargo-cache"
    subprocess.run(
        ["cargo", "generate-lockfile"],
        cwd=root,
        env=dict(env, CARGO_HOME=str(home), CARGO_NET_OFFLINE="false"),
        check=True,
    )
    cached = next((home / "git/checkouts").glob("*/*/code"))
    cache_call = connect(CARGO_HOME=str(home))
    content(cache_call("completion", file=str(cached)))
    assert cache_call(
        "completion", file=str(cached.parent / "examples/independent/unused.rs")
    ).get("isError")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp, ExitStack() as stack:
        run(Path(sys.argv[1]).resolve(), Path(tmp), stack)
    print(
        "Cargo graph races, invalidation, no-lock dependencies, session isolation and invalid replies passed."
    )
