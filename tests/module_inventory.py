"""Check module admission and removal through a persistent MCP client on Unix."""

from contextlib import ExitStack
from pathlib import Path
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "experiments"))
from benchmark_sessions import launch


def check(binary, engine, tmp, stack):
    root = tmp / "app"
    src = root / "src"
    vendor = root / "vendored"
    external = tmp / "shared"
    src.mkdir(parents=True)
    external.mkdir()
    (vendor / "src").mkdir(parents=True)
    (vendor / "Cargo.toml").write_text(
        '[package]\nname="vendor"\nversion="0.1.0"\n[workspace]\n'
    )
    (vendor / "src/lib.rs").write_text("pub struct VendorMarker;")
    (root / "Cargo.toml").write_text(
        '[package]\nname="app"\nversion="0.1.0"\n[workspace]\nexclude=["vendored"]\n'
        '[dependencies]\nvendor={path="vendored"}\n'
    )
    nested = src / "independent"
    nested.mkdir()
    (nested / "Cargo.toml").write_text("[workspace]\n")
    (nested / "item.rs").write_text("pub struct Imported;")
    lib = src / "lib.rs"
    lib.write_text(
        'pub struct ParentMarker;\n#[path="independent/item.rs"] pub mod imported;\n'
        '#[path="../../shared/tree.rs"] pub mod tree;\n'
    )
    tree = external / "tree.rs"
    declarations = (
        '#[cfg_attr(all(), path="renamed.rs")] pub mod conditional;\n'
        '#[cfg(any())] mod dormant;\ninclude!("included.rs");\npub mod a; pub mod b;\n'
    )
    tree.write_text(declarations)
    for name in ("renamed", "dormant", "included"):
        (external / f"{name}.rs").write_text(f"pub fn {name}() {{}}")
    common = external / "common.rs"
    common.write_text("pub mod child;")
    for alias in ("a", "b"):
        (external / f"{alias}.rs").symlink_to(common)
        (external / alias).mkdir()
        (external / alias / "child.rs").write_text("pub struct Child;")
    subprocess.run(["cargo", "check", "--offline"], cwd=root, check=True)
    real = launch(binary, engine, tmp / "real", stack)

    def query(client, op, **args):
        return client(dict(workspace=str(root), operation=op, **args))

    def parent_symbols():
        reply = query(real, "workspace_symbols", query="ParentMarker")
        assert "ParentMarker" in str(reply.get("structuredContent")), reply

    parent_symbols()
    reply = query(real, "document_symbols", file="vendored/src/lib.rs")
    assert "VendorMarker" in str(reply.get("structuredContent")), reply
    parent_symbols()

    mock = launch(
        binary,
        Path(__file__).with_name("partial_engine.py").resolve(),
        tmp / "mock",
        stack,
    )

    def admits(path, expected=True):
        reply = query(mock, "completion", file=str(path))
        assert (not reply.get("isError")) == expected, (path, reply)

    for path in (
        nested / "item.rs",
        external / "renamed.rs",
        external / "included.rs",
        external / "a/child.rs",
        external / "b/child.rs",
    ):
        admits(path)
    admits(external / "dormant.rs", False)
    tree.write_text(declarations + "pub fn incomplete(")
    admits(external / "included.rs")
    tree.write_text(declarations.replace('include!("included.rs");', ""))
    admits(external / "included.rs", False)
    closed = query(mock, "workspace_symbols", query="closed")
    assert (external / "included.rs").as_uri() in str(
        closed.get("structuredContent")
    ), closed


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        check(
            Path(sys.argv[1]).resolve(),
            Path(sys.argv[2]).resolve(),
            Path(directory),
            stack,
        )
    print(
        "Workspace routing, module aliases, conditional paths, includes and removal passed."
    )
