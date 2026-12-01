"""Run the release workspace benchmarks against pinned, locally prepared upstream checkouts."""

import argparse
from contextlib import ExitStack
from dataclasses import dataclass
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import time

from benchmark_sessions import launch, percentiles


@dataclass(frozen=True)
class Project:
    commit: str
    member: str
    dependency: str
    import_name: str
    marker: str
    symbol: str
    submodules: tuple[str, ...] = ()


PROJECTS = {
    "rust-analyzer": Project(
        "aaddfb73fd95f2c0bf001b474dca91ae28bcce3a",
        "crates/ide",
        "crates/ide-db",
        "ide_db",
        "RootDatabase::new(lru_capacity)",
        "RootDatabase",
    ),
    "cargo": Project(
        "c24e1064277fe51ab72011e2612e556ac56addf7",
        "crates/cargo-test-support",
        "crates/cargo-util",
        "cargo_util",
        "pub use cargo_util::ProcessBuilder;",
        "ProcessBuilder",
    ),
    "rust": Project(
        "29483883eed69d5fb4db01964cdf2af4d86e9cb2",
        "compiler/rustc_span",
        "compiler/rustc_data_structures",
        "rustc_data_structures",
        "use rustc_data_structures::stable_hasher::HashingControls;",
        "HashingControls",
        ("library/backtrace", "library/stdarch", "src/tools/cargo"),
    ),
}


def git(root, *args):
    return subprocess.check_output(["git", "-C", root, *args])


def snapshot(root, copy, project):
    if git(root, "rev-parse", "HEAD").decode().strip() != project.commit:
        raise ValueError(f"{root} must be at {project.commit}")

    def extract(repo, revision, destination):
        destination.mkdir(parents=True, exist_ok=True)
        archive = copy.parent / "source.tar"
        subprocess.run(
            ["git", "-C", repo, "archive", "-o", archive, revision], check=True
        )
        subprocess.run(["tar", "-xf", archive, "-C", destination], check=True)
        archive.unlink()

    extract(root, project.commit, copy)
    for name in project.submodules:
        revision = git(root, "rev-parse", f"{project.commit}:{name}").decode().strip()
        if git(root / name, "rev-parse", "HEAD").decode().strip() != revision:
            raise ValueError(f"Initialize pinned submodule {name} in {root}")
        extract(root / name, revision, copy / name)


def position(path, marker, symbol):
    text = path.read_text().splitlines()
    (line,) = [i for i, value in enumerate(text) if marker in value]
    prefix = text[line][: text[line].index(marker) + marker.index(symbol)]
    return dict(
        file=str(path), line=line + 1, column=len(prefix.encode("utf-16-le")) // 2 + 1
    )


def run(root, project, bridge, engine, samples, trials):
    elapsed = {}

    def measure(label, client, workspace, operation, verify, params):
        start = time.perf_counter_ns()
        reply = client(dict(workspace=str(workspace), operation=operation, **params))
        duration = (time.perf_counter_ns() - start) / 1e6
        if reply.get("isError"):
            raise RuntimeError(reply)
        result = reply["structuredContent"]["result"]
        if not verify(result):
            raise ValueError(f"{label} returned an unexpected answer: {result!r}")
        elapsed.setdefault(label, []).append(duration)

    with tempfile.TemporaryDirectory(prefix="glancer-bench-") as directory:
        tmp = Path(directory)
        workspace = tmp / "project"
        snapshot(root, workspace, project)
        member = workspace / project.member
        source = member / "src/lib.rs"
        dependency = workspace / project.dependency / "src/lib.rs"
        target = position(source, project.marker, project.symbol)
        prefix = dependency.parent.as_uri() + "/"

        def definition(result):
            locations = result if isinstance(result, list) else [result]
            return any(
                isinstance(loc, dict)
                and loc.get("uri", loc.get("targetUri", "")).startswith(prefix)
                for loc in locations
            )

        caller = f"fn bridge_benchmark_caller() {{ let _ = {project.import_name}::bridge_benchmark_type(); }}"
        with source.open("a") as out:
            out.write("\n" + caller + "\n")
        original = dependency.read_bytes()

        def save(kind):
            dependency.write_bytes(
                original
                + f"\npub fn bridge_benchmark_type() -> {kind} {{ 0 }}\n".encode()
            )

        fixture = workspace / "bridge-benchmark-independent"
        fixture.mkdir()
        (fixture / "Cargo.toml").write_text(
            '[workspace]\n[package]\nname="independent"\nversion="0.1.0"\n'
        )
        (fixture / "src").mkdir()
        unrelated = fixture / "src/lib.rs"
        unrelated.touch()
        edit_target = position(source, caller, "bridge_benchmark_type")
        for trial in range(trials):
            save("u8")
            with ExitStack() as stack:
                client = launch(bridge, engine, tmp / f"runtime-{trial}", stack)
                measure(
                    "cold_definition",
                    client,
                    workspace,
                    "definition",
                    definition,
                    target,
                )
                for _ in range(samples):
                    for name, cwd in (("root", workspace), ("member", member)):
                        measure(
                            f"warm_definition_{name}",
                            client,
                            cwd,
                            "definition",
                            definition,
                            target,
                        )
                        measure(
                            f"warm_hover_{name}",
                            client,
                            cwd,
                            "hover",
                            lambda value: project.symbol in str(value),
                            target,
                        )
                for i in range(samples):
                    unrelated.write_text(f"pub const VALUE: usize = {i};\n")
                    measure(
                        "unrelated_edit_definition",
                        client,
                        workspace,
                        "definition",
                        definition,
                        target,
                    )
                    kind = ("u16", "u32")[i % 2]
                    save(kind)
                    measure(
                        "saved_dependency_hover",
                        client,
                        member,
                        "hover",
                        lambda value: kind in str(value),
                        edit_target,
                    )
    return {
        name: dict(samples_ms=values, **percentiles(values))
        for name, values in elapsed.items()
    }


def binary_id(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("checkouts", "bridge", "engine", "output"):
        parser.add_argument("--" + arg, type=Path, required=True)
    parser.add_argument(
        "--projects", nargs="+", choices=PROJECTS, default=list(PROJECTS)
    )
    parser.add_argument("--samples", type=int, default=10)
    parser.add_argument("--trials", type=int, default=3)
    args = parser.parse_args()
    if min(args.samples, args.trials) < 1:
        parser.error("samples and trials must be positive")
    bridge, engine = args.bridge.resolve(), args.engine.resolve()
    report = dict(
        bridge_sha256=binary_id(bridge),
        engine_sha256=binary_id(engine),
        engine_version=subprocess.check_output(
            [engine, "--version"], text=True
        ).strip(),
        trials=args.trials,
        samples_per_trial=args.samples,
        projects={},
    )
    for name in args.projects:
        project = PROJECTS[name]
        root = (args.checkouts / name).resolve()
        report["projects"][name] = dict(
            commit=project.commit,
            rustc=subprocess.check_output(
                ["rustc", "-Vv"], cwd=root, text=True
            ).strip(),
            timings_ms=run(root, project, bridge, engine, args.samples, args.trials),
        )
    args.output.write_text(json.dumps(report, indent=2) + "\n")
