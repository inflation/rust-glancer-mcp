"""Check linked Rust modules and mapped writes with explicit timestamp updates against the real engine on Unix."""

from contextlib import ExitStack
import mmap
import os
from pathlib import Path
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "experiments"))
from benchmark_sessions import launch


def run(binary, engine, tmp, stack):
    root = tmp / "pkg"
    src = root / "src"
    src.mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        '[package]\nname="review"\nversion="0.1.0"\nedition="2021"\n[workspace]\n'
    )
    link = src / "linked"
    outside = tmp / "outside"
    outside.mkdir()
    link.symlink_to(outside, target_is_directory=True)
    (outside / "cycle").symlink_to(src, target_is_directory=True)
    single = tmp / "separate.rs"
    lib = src / "lib.rs"
    lines = [
        "mod provider;",
        "mod linked;",
        "pub fn f(){ let _ = provider::answer(); }",
        "pub fn g(){ let _ = linked::answer(); }",
    ]
    lib.write_text("\n".join(lines) + "\n")
    old = b"pub fn answer() -> u16 { 0 }\n"
    single.write_bytes(old)
    provider = src / "provider.rs"
    provider.write_bytes(old)
    (outside / "mod.rs").write_bytes(old)
    examples = tmp / "examples"
    examples.mkdir()
    (root / "examples").symlink_to(examples, target_is_directory=True)
    nested = tmp / "test-targets/integration"
    nested.mkdir(parents=True)
    (root / "tests").symlink_to(nested.parent, target_is_directory=True)
    rpc = launch(binary, engine, tmp / "runtime", stack)

    def hover(line, expected):
        response = rpc(
            dict(
                workspace=str(root),
                operation="hover",
                file=str(lib),
                line=line,
                column=lines[line - 1].index("answer") + 2,
            )
        )
        assert expected in str(response["structuredContent"]["result"]), response

    invalid = os.fsencode(tmp) + b"/non-utf8-\xff.rs"
    with open(invalid, "wb") as output:
        output.write(b"pub struct Example;")
    alias = src / "invalid.rs"
    os.symlink(invalid, alias)
    reply = rpc(dict(workspace=str(root), operation="hover", file=str(alias)))
    assert reply.get("isError") and "UTF-8" in str(reply), reply
    alias.unlink()
    rejected = subprocess.run(
        [binary, "query", root, "hover", "--file", invalid], capture_output=True
    )
    assert rejected.returncode == 1 and b"UTF-8" in rejected.stderr, rejected

    # Cargo may declare a target outside the directory containing its manifest.
    external = tmp / "external"
    external.mkdir()
    target = external / "library.rs"
    target.write_text("pub struct ExternalTarget;")
    package = tmp / "other-package"
    package.mkdir()
    (package / "Cargo.toml").write_text(
        '[package]\nname="external-target"\nversion="0.1.0"\n[lib]\npath="../external/library.rs"\n[workspace]\n'
    )
    assert not rpc(dict(workspace=str(package), operation="capabilities")).get(
        "isError"
    )
    helper = external / "helper.rs"
    helper.write_text("pub struct Helper;")
    target.write_text("mod helper; pub struct UpdatedExternalTarget;")
    reply = rpc(
        dict(workspace=str(package), operation="document_symbols", file=str(target))
    )
    assert "UpdatedExternalTarget" in str(reply.get("structuredContent")), reply
    reply = rpc(
        dict(workspace=str(package), operation="document_symbols", file=str(helper))
    )
    assert "Helper" in str(reply.get("structuredContent")), reply
    sibling = external / "unrelated.rs"
    sibling.write_text("pub struct Unrelated;")
    assert rpc(
        dict(workspace=str(package), operation="document_symbols", file=str(sibling))
    ).get("isError")

    unusual = tmp / "unusual"
    unusual.mkdir()
    (unusual / "Cargo.toml").write_text(
        '[package]\nname="unusual"\nversion="0.1.0"\n[workspace]\n[lib]\npath="code"\n'
    )
    (unusual / "code").write_text(
        "pub struct UnusualTarget;\npub type Alias = UnusualTarget;\n"
    )
    response = rpc(
        dict(workspace=str(unusual), operation="document_symbols", file="code")
    )
    assert "UnusualTarget" in str(response.get("structuredContent")), response
    definition = rpc(
        dict(
            workspace=str(unusual),
            operation="definition",
            file="code",
            line=2,
            column=19,
        )
    )
    assert (unusual / "code").as_uri() in str(definition.get("structuredContent")), (
        definition
    )
    (unusual / "code").write_text("pub struct UpdatedTarget;")
    updated = rpc(
        dict(workspace=str(unusual), operation="document_symbols", file="code")
    )
    assert "UpdatedTarget" in str(updated.get("structuredContent")), updated

    fixture = root / "fixtures/nested"
    (fixture / "src").mkdir(parents=True)
    (fixture / "Cargo.toml").write_text(
        '[package]\nname="independent"\nversion="0.1.0"\n[workspace]\n'
    )
    (fixture / "src/lib.rs").write_text("pub struct UnrelatedFixture;")
    with lib.open("a") as f:
        f.write("pub struct MainMarker;\n")

    def workspace_symbols():
        return rpc(
            dict(workspace=str(root), operation="workspace_symbols", query="MainMarker")
        )

    assert "MainMarker" in str(workspace_symbols().get("structuredContent"))
    (fixture / "src/lib.rs").write_text("pub struct UpdatedFixture;")
    assert "MainMarker" in str(workspace_symbols().get("structuredContent"))
    assert rpc(
        dict(
            workspace=str(root),
            operation="document_symbols",
            file=str(fixture / "src/lib.rs"),
        )
    ).get("isError")
    symbols = rpc(
        dict(
            workspace=str(package),
            operation="workspace_symbols",
            query="UpdatedExternalTarget",
        )
    )
    assert "UpdatedExternalTarget" in str(symbols.get("structuredContent")), symbols
    hover(3, "u16")
    hover(4, "u16")

    def linked_document(file, expected):
        response = rpc(
            dict(workspace=str(root), operation="document_symbols", file=file)
        )
        assert expected in str(response.get("structuredContent", {})), response

    linked_document("src/linked/mod.rs", "answer")
    sibling = outside / "unreferenced.rs"
    sibling.write_text("pub struct Unreferenced;")
    rejected = rpc(
        dict(workspace=str(root), operation="document_symbols", file=str(sibling))
    )
    assert rejected.get("isError"), rejected
    for file, name in [
        (examples / "new.rs", "AddedExample"),
        (nested / "main.rs", "AddedTest"),
    ]:
        file.write_text(f"pub struct {name}; fn main() {{}}")
        linked_document(str(file), name)
    unrelated_example = examples / "nested/helper.rs"
    unrelated_example.parent.mkdir()
    unrelated_example.write_text("pub struct Unrelated;")
    reply = rpc(
        dict(
            workspace=str(root),
            operation="document_symbols",
            file=str(unrelated_example),
        )
    )
    assert reply.get("isError"), reply
    unrelated = tmp / "unrelated.rs"
    unrelated.write_bytes(old)
    rejected = rpc(
        dict(workspace=str(root), operation="document_symbols", file=str(unrelated))
    )
    assert rejected.get("isError"), rejected
    (outside / "mod.rs").write_bytes(old.replace(b"u16", b"u32"))
    hover(4, "u32")
    replacement = tmp / "replacement"
    replacement.mkdir()
    (replacement / "mod.rs").write_bytes(old.replace(b"u16", b"u64"))
    alias = src / "next"
    alias.symlink_to(replacement, target_is_directory=True)
    os.replace(alias, link)
    hover(4, "u64")
    linked_document("src/linked/mod.rs", "answer")
    rejected = rpc(
        dict(
            workspace=str(root),
            operation="document_symbols",
            file=str(outside / "mod.rs"),
        )
    )
    assert rejected.get("isError"), rejected
    with provider.open("r+b") as f, mmap.mmap(f.fileno(), 0) as mapping:
        mapping[:] = old.replace(b"u16", b"u32")
        mapping.flush()
    # Mapped writes can be invisible to the backend. Signal this save explicitly.
    os.utime(provider, None)
    hover(3, "u32")
    extensionless = tmp / "module-source"
    single.rename(extensionless)
    (src / "separate.rs").symlink_to(extensionless)
    with lib.open("a") as f:
        f.write("mod separate;\n")
    linked_document("src/separate.rs", "answer")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        run(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), Path(tmp), stack)
    print("Linked module edits, cycles, retargeting and mapped saves passed.")
