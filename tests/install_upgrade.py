"""Check Unix release activation using already built binaries."""

from pathlib import Path
from tempfile import TemporaryDirectory
import os
import subprocess
import sys


def test(tmp, bridge, engine):
    dest = tmp / "install"
    commands = tmp / "bin"
    env = dict(
        os.environ,
        RUST_GLANCER_INSTALL_DIR=str(dest),
        RUST_GLANCER_BIN_DIR=str(commands),
    )
    script = Path(__file__).resolve().parents[1] / "scripts/publish.sh"

    def publish(*args, check=True):
        return subprocess.run(
            ["bash", script, *args], env=env, check=check, capture_output=True
        )

    publish(engine, bridge)
    first = (dest / "current").resolve()
    assert (dest / "rust-glancer").resolve().parent == first
    assert publish(engine, tmp / "missing", check=False).returncode
    assert (dest / "current").resolve() == first
    legacy = dest / "rust-glancer-bridge"
    legacy.symlink_to("current/rust-glancer-bridge")
    publish(engine, bridge)
    assert not legacy.is_symlink()
    second = (dest / "current").resolve()
    assert first != second and (first / "rust-glancer-mcp").exists()
    assert (
        (dest / "rust-glancer-mcp").resolve().parent
        == (dest / "rust-glancer").resolve().parent
        == second
    )
    subprocess.run(
        [dest / "rust-glancer-mcp", "--help"], check=True, stdout=subprocess.DEVNULL
    )

    for bindir in (commands, dest):
        env["RUST_GLANCER_BIN_DIR"] = str(bindir)
        publish(engine, bridge)
        for name, args in (
            ("rust-glancer-mcp", ["--help"]),
            ("rust-glancer-query", ["--help"]),
            ("rust-glancer-mcp", ["query", "--help"]),
        ):
            output = subprocess.check_output(
                [bindir / name, *args], env=env, text=True, timeout=5
            )
            assert output.startswith("rust-glancer-mcp [mcp | query"), (
                name,
                args,
                output,
            )
        assert not (bindir / "rust-glancer-bridge").exists()


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        test(Path(tmp), *map(Path, sys.argv[1:]))
    print("Initial install, failed staging and release switch passed.")
