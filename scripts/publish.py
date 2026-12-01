"""Publish a matched engine and bridge with one atomic release switch on Unix."""

import fcntl
import hashlib
import os
import re
from pathlib import Path
import shlex
import shutil
import sys
import tempfile
from contextlib import ExitStack


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            h.update(block)
    return h.digest()


def publish(engine, bridge, dest, bindir):
    versions = dest / "versions"
    versions.mkdir(parents=True, exist_ok=True)
    bindir.mkdir(parents=True, exist_ok=True)
    current = dest / "current"
    key = hashlib.sha256(digest(engine) + digest(bridge)).hexdigest()
    release = versions / key
    with (dest / "install.lock").open("a") as lock, ExitStack() as stack:
        fcntl.flock(lock, fcntl.LOCK_EX)
        previous = current.resolve() if current.is_symlink() else None
        if current.exists() and not current.is_symlink():
            raise ValueError(f"Expected release symlink at {current}")
        stages = {}

        def stage(directory):
            if directory not in stages:
                stages[directory] = Path(
                    stack.enter_context(tempfile.TemporaryDirectory(dir=directory))
                )
            return stages[directory]

        candidate = None
        if not release.exists():
            candidate = stage(versions) / "release"
            candidate.mkdir()
            for src, name in ((engine, "rust-glancer"), (bridge, "rust-glancer-mcp")):
                shutil.copyfile(src, candidate / name)
                (candidate / name).chmod(0o755)
            (candidate / ".lease").touch()
        replacements = {}
        for name in ("rust-glancer", "rust-glancer-mcp"):
            link = stage(dest) / ("link-" + name)
            link.symlink_to(Path("current") / name)
            replacements[dest / name] = link
        for mode in ("mcp", "query"):
            name = "rust-glancer-" + mode
            script = stage(bindir) / ("wrapper-" + mode)
            lines = ["#!/usr/bin/env bash", "set -euo pipefail"]
            if activate := os.getenv("RUST_GLANCER_ACTIVATE"):
                lines.append("source " + shlex.quote(str(Path(activate).absolute())))
            lines.append("default_dir=" + shlex.quote(str(dest)))
            if mode == "query":
                lines.append('set -- query "$@"')
            lines.append(
                'exec "${RUST_GLANCER_INSTALL_DIR:-$default_dir}/current/rust-glancer-mcp" "$@"'
            )
            script.write_text("\n".join(lines) + "\n")
            script.chmod(0o755)
            replacements[bindir / name] = script
        active = stage(dest) / "active"
        active.symlink_to(release.relative_to(dest))
        predecessor = dest / ".previous-release"
        if previous != release and previous is not None:
            pointer = stage(dest) / "predecessor"
            pointer.write_text(str(previous))
            replacements[predecessor] = pointer
        elif predecessor.is_file():
            previous = Path(predecessor.read_text())
        replacements[current] = active
        backups = {}
        for path in replacements:
            if path.is_dir() and (path != current or not path.is_symlink()):
                raise IsADirectoryError(str(path))
            if path.is_symlink() or path.exists():
                copy = stage(path.parent) / ("backup-" + path.name)
                os.link(path, copy, follow_symlinks=False)
                backups[path] = copy
        replaced = []
        if candidate is not None:
            candidate.rename(release)
        try:
            for path, staged in replacements.items():
                os.replace(staged, path)
                replaced.append(path)
        except BaseException:
            for path in reversed(replaced):
                if path in backups:
                    os.replace(backups[path], path)
                else:
                    path.unlink()
            if candidate is not None:
                shutil.rmtree(release)
            raise
        try:
            legacy = dest / "rust-glancer-bridge"
            if (
                legacy.is_symlink()
                and os.readlink(legacy) == "current/rust-glancer-bridge"
            ):
                legacy.unlink()
            for old in versions.iterdir():
                if (
                    old in (release, previous)
                    or old.is_symlink()
                    or not re.fullmatch(r"[0-9a-f]{64}", old.name)
                ):
                    continue
                try:
                    with (old / ".lease").open("r+") as lease:
                        fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        if {f.name for f in old.iterdir()} == {
                            ".lease",
                            "rust-glancer",
                            "rust-glancer-mcp",
                        }:
                            shutil.rmtree(old)
                except (FileNotFoundError, BlockingIOError):
                    continue
        except OSError as error:
            print(f"Release activated. Cleanup deferred: {error}", file=sys.stderr)
        print(f"Installed rust-glancer-mcp and rust-glancer-query in {bindir}")


if __name__ == "__main__":
    publish(*(Path(p).resolve() for p in sys.argv[1:]))
