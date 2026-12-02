"""Run against an installed bridge with the pinned engine and rust-src available."""

import concurrent.futures
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

binary = Path(sys.argv[1]).resolve()
bindir = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else binary.parent
query_exe = bindir / ("rust-glancer-query" + (".exe" if os.name == "nt" else ""))
mcp_exe = bindir / ("rust-glancer-mcp" + (".exe" if os.name == "nt" else ""))


def children(pid):
    if os.name == "nt":
        output = subprocess.check_output(
            [
                "powershell.exe",
                "-NoProfile",
                "-Command",
                f'(Get-CimInstance Win32_Process -Filter "ParentProcessId={pid}").ProcessId',
            ],
            text=True,
        )
        return {int(line) for line in output.splitlines() if line.strip()}
    rows = subprocess.check_output(["ps", "-eo", "pid=,ppid="], text=True)
    return {
        int(row.split()[0]) for row in rows.splitlines() if int(row.split()[1]) == pid
    }


def smoke(tmp, host_log):
    shutil.copytree(
        Path(__file__).with_name("fixture"), tmp / "fixture",
        ignore=shutil.ignore_patterns("target"),
    )
    root = tmp / "fixture/project"
    source = root / "src/lib.rs"
    source.write_text(
        source.read_text()
        + """
pub fn message(n: u32) -> String { format!("value {n}") }
pub fn double(value: u32) -> u32 { value * 2 }
pub fn usage() -> u32 { let _ = "😀"; let value = double(21); value }
pub fn member(value: String) -> usize { value.len() }
pub trait Work { fn work(&self); }
impl Work for Target {}
pub fn typed(x: Target) -> Target { x }
""",
        encoding="utf-8",
    )
    provider = source.with_name("provider.rs")
    provider.write_text("pub fn saved_value() -> u32 { 1 }\n")
    with source.open("a") as f:
        f.write(
            "mod provider;\npub fn consume() { let _ = provider::saved_value(); }\n"
        )
    original = source.read_bytes()
    # Exercise a member-relative file while the host keys its engine by the virtual workspace.
    (root.parent / "Cargo.toml").write_text(
        '[workspace]\nmembers=["project"]\nexclude=["dependency"]\nresolver="2"\n'
    )
    (root / "Cargo.lock").rename(root.parent / "Cargo.lock")
    # The external dependency must remain outside the canonical workspace.
    dependency = tmp / "dependency"
    (root.parent / "dependency").rename(dependency)
    manifest = root / "Cargo.toml"
    manifest.write_text(
        manifest.read_text().replace("../dependency", "../../dependency")
    )
    env = dict(os.environ, XDG_RUNTIME_DIR=str(tmp))
    qcmd = [query_exe] if query_exe.exists() else [binary, "query"]

    def query(op, **args):
        command = [*qcmd, root, op]
        for key, value in args.items():
            command += [
                "--" + key,
                json.dumps(value) if isinstance(value, dict) else str(value),
            ]
        result = subprocess.run(
            command, env=env, timeout=180, capture_output=True,
            encoding="utf-8", check=True,
        )
        return json.loads(result.stdout)

    def doc(op, **args):
        return query(op, file="src/lib.rs", **args)["result"]

    def pos(marker, offset=1):
        for line, text in enumerate(source.read_text(encoding="utf-8").splitlines(), 1):
            if marker in text:
                start = text.index(marker) + offset
                return dict(
                    line=line, column=1 + len(text[:start].encode("utf-16-le")) // 2
                )
        raise AssertionError(marker)

    # Start a foreground host so this test can clean up only the instance it owns.
    host_binary = binary
    location = binary.with_name("rust-glancer-mcp-launcher-v2.location")
    if not location.is_file():
        location = binary.with_name("rust-glancer-mcp-launcher.location")
    if os.name == "nt" and location.is_file():
        pointer = Path(location.read_text(encoding="utf-8").strip())
        host_binary = Path(pointer.read_text(encoding="utf-8").strip())
    host = subprocess.Popen([host_binary, "--shared-server"], env=env, stderr=host_log)
    mcp = subprocess.Popen(
        [mcp_exe] if mcp_exe.exists() else [binary, "mcp"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        env=env,
        text=True,
        encoding="utf-8",
    )

    def rpc(method, params, ident=1):
        mcp.stdin.write(
            json.dumps(dict(jsonrpc="2.0", id=ident, method=method, params=params))
            + "\n"
        )
        mcp.stdin.flush()
        return json.loads(mcp.stdout.readline())["result"]

    def call(args):
        return rpc(
            "tools/call",
            {"name": "inspect_rust", "arguments": dict(workspace=str(root), **args)},
        )

    try:
        assert (
            rpc(
                "initialize",
                {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"},
                },
            )["protocolVersion"]
            == "2025-06-18"
        )
        mcp.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        mcp.stdin.flush()
        assert rpc("tools/list", {})["tools"][0]["name"] == "inspect_rust"
        with concurrent.futures.ThreadPoolExecutor() as pool:
            future = pool.submit(query, "operations")
            caps = call({"operation": "capabilities"})["structuredContent"]
            operations = {o["name"] for o in future.result()["operations"]}
        assert caps["positionEncoding"] == "utf-16" and len(operations) == 22, (
            operations
        )
        engines = children(host.pid)
        assert len(engines) == 1, engines
        assert call({"operation": "unknown"})["isError"]
        mcp.stdin.close()
        assert mcp.wait(timeout=5) == 0
        assert doc("document_symbols")
        point = pos("double(21)")
        assert doc("definition", **point)
        assert "double" in str(doc("hover", **point))
        assert len(doc("references", **point)) >= 2
        assert doc("implementation", **pos("Marker {}"))
        assert query("workspace_symbols", query="glancer_smoke")["result"]
        assert doc("document_highlights", **point)
        assert doc("type_definition", **pos("x: Target", 0))
        # A one-line function may legitimately have no foldable region.
        assert isinstance(doc("folding_ranges"), list)
        r = dict(
            line=1, column=1, end_line=point["line"], end_column=point["column"] + 8
        )
        assert isinstance(doc("inlay_hints", **r), list)
        assert doc("signature_help", **pos("double(21)", 7))["signatures"]
        completion = doc("completion", **pos("value.len()", 6))
        items = completion if isinstance(completion, list) else completion["items"]
        item = next(i for i in items if i["label"].startswith("len"))
        resolved = query("completion_resolve", item=item)["result"]
        assert resolved["label"] == item["label"]
        for op, args in [("semantic_tokens", {}), ("semantic_tokens_range", r)]:
            data = doc(op, **args)["data"]
            legend = caps["semanticTokensProvider"]["legend"]["tokenTypes"]
            assert (
                data and len(data) % 5 == 0 and all(t < len(legend) for t in data[3::5])
            ), (op, data[:30], len(legend))
        assert doc("prepare_rename", **point)
        assert "renamed" in json.dumps(doc("rename", **point, new_name="renamed"))
        assert doc("formatting")
        target = pos("Work for Target {}", len("Work for Target {"))
        actions = doc(
            "code_actions",
            **target,
            end_line=target["line"],
            end_column=target["column"],
        )
        assert actions and any("edit" in a for a in actions), actions
        assert original == source.read_bytes()
        dep = dependency / "src/lib.rs"
        timings = []
        for _ in range(5):
            start = time.monotonic()
            assert query("document_symbols", file=dep)["result"]
            timings.append(round(1000 * (time.monotonic() - start)))
        print("Warm dependency queries (ms):", timings)
        for _ in range(3):
            start = time.monotonic()
            subprocess.run(
                ["cargo", "metadata", "--offline", "--locked", "--format-version", "1"],
                cwd=root,
                stdout=subprocess.DEVNULL,
                check=True,
                env=env,
            )
            print(
                "Cargo metadata alone (ms):", round(1000 * (time.monotonic() - start))
            )
        start = time.monotonic()
        assert not query("workspace_symbols", query="no_such_marker_zxy")["result"]
        print("Warm empty symbol query (s):", round(time.monotonic() - start, 2))
        # Edit an unopened module and immediately query only its caller.
        assert "u32" in str(doc("hover", **pos("provider::saved_value", 11)))
        provider.write_text("pub fn saved_value() -> bool { true }\n")
        assert "bool" in str(doc("hover", **pos("provider::saved_value", 11)))
        if sys.platform.startswith("linux"):
            # The Linux watcher also registers file inodes outside their parent watch.
            alias = tmp / "provider-alias.rs"
            os.link(provider, alias)
            assert "bool" in str(doc("hover", **pos("provider::saved_value", 11)))
            alias.write_text("pub fn saved_value() -> u16 { 9 }\n")
            assert "u16" in str(doc("hover", **pos("provider::saved_value", 11)))
        query("document_symbols", file="src/provider.rs")
        provider.write_bytes(b"// invalid UTF-8 \xff")
        # Once the bridge closes an unreadable document, the engine may read its
        # invalid on-disk bytes while analyzing another module in the same crate.
        try:
            assert "double" in str(doc("hover", **point))
        except subprocess.CalledProcessError as err:
            assert (
                str(provider) in (err.stderr or "") and "not valid UTF-8" in err.stderr
            ), err
        invalid = subprocess.run(
            [*qcmd, root, "document_symbols", "--file", provider],
            env=env,
            capture_output=True,
            text=True,
        )
        assert invalid.returncode and str(provider) in invalid.stderr, invalid
        provider.write_text("pub fn saved_value() -> bool { true }\n")
        assert "bool" in str(doc("hover", **pos("provider::saved_value", 11)))
        source.write_bytes(original + b"\npub fn added_after_open() {}\n")
        assert "added_after_open" in str(
            query("workspace_symbols", query="added_after_open")
        )
        assert "added_after_open" in str(doc("document_symbols"))
        assert children(host.pid) == engines
        os.kill(engines.pop(), signal.SIGTERM if os.name == "nt" else signal.SIGKILL)
        start = time.monotonic()
        assert not query("workspace_symbols", query="no_such_marker_zxy")["result"]
        print(
            "Cold empty symbol query after LSP restart (s):",
            round(time.monotonic() - start, 2),
        )
        assert "added_after_open" in str(doc("document_symbols"))
        assert len(children(host.pid)) == 1
        # Keep the old source file alive while changing which path Cargo resolves.
        # Use equal-length paths and restore mtime to exercise content invalidation.
        for _ in range(3):
            assert query("document_symbols", file=dep)["result"]
        old_manifest = manifest.read_bytes()
        stamp = manifest.stat()
        replacement = dependency.with_name("replacemen")
        shutil.copytree(dependency, replacement)
        manifest.write_bytes(
            old_manifest.replace(b"../../dependency", b"../../replacemen")
        )
        os.utime(manifest, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
        definition = doc("definition", **pos("dependency_marker()", 2))
        assert replacement.joinpath("src/lib.rs").resolve().as_uri() in str(
            definition
        ), definition
        denied = subprocess.run(
            [*qcmd, root, "document_symbols", "--file", dep],
            env=env,
            capture_output=True,
            text=True,
        )
        assert (
            denied.returncode and "outside workspace and dependencies" in denied.stderr
        ), denied
        manifest.write_bytes(old_manifest)
        assert query("document_symbols", file=dep)["result"]
        if os.name == "posix":
            # The manifest stays byte-for-byte identical while the link is replaced.
            alias = tmp / "dep-link"
            alias.symlink_to(dependency, target_is_directory=True)
            manifest.write_bytes(
                old_manifest.replace(b"../../dependency", b"../../dep-link")
            )
            assert "u32" in str(doc("hover", **pos("dependency_marker()", 2)))
            (replacement / "src/lib.rs").write_text(
                "pub fn dependency_marker() -> bool { true }\n"
            )
            new_link = tmp / "dep-link-next"
            new_link.symlink_to(replacement, target_is_directory=True)
            new_link.replace(alias)
            assert "bool" in str(doc("hover", **pos("dependency_marker()", 2)))
        print("Dependency path invalidation passed.")
        print("All live operations, MCP discovery, previews and saved edits passed.")
    finally:
        if mcp.poll() is None:
            mcp.kill()
            mcp.wait()
        host.terminate()
        host.wait(timeout=15)


with tempfile.TemporaryDirectory() as directory, tempfile.TemporaryFile() as host_log:
    try:
        smoke(Path(directory), host_log)
    except Exception as error:
        if isinstance(error, subprocess.CalledProcessError) and error.stderr:
            print(error.stderr.strip(), file=sys.stderr)
        host_log.seek(0)
        sys.stderr.write(host_log.read().decode("utf-8", errors="replace"))
        raise
