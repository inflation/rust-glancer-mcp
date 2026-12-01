"""Run the release workspace benchmarks against pinned, locally prepared upstream checkouts."""

import argparse
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
import hashlib
import json
import os
import threading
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
    definition_file: str
    submodules: tuple[str, ...] = ()


PROJECTS = {
    "rust-analyzer": Project(
        "aaddfb73fd95f2c0bf001b474dca91ae28bcce3a",
        "crates/ide",
        "crates/ide-db",
        "ide_db",
        "RootDatabase::new(lru_capacity)",
        "RootDatabase",
        "src/lib.rs",
    ),
    "cargo": Project(
        "c24e1064277fe51ab72011e2612e556ac56addf7",
        "crates/cargo-test-support",
        "crates/cargo-util",
        "cargo_util",
        "pub use cargo_util::ProcessBuilder;",
        "ProcessBuilder",
        "src/process_builder.rs",
    ),
    "rust": Project(
        "29483883eed69d5fb4db01964cdf2af4d86e9cb2",
        "compiler/rustc_span",
        "compiler/rustc_data_structures",
        "rustc_data_structures",
        "use rustc_data_structures::stable_hasher::HashingControls;",
        "HashingControls",
        "src/stable_hasher.rs",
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


@contextmanager
def engine_trace(directory, trial):
    if directory is None:
        yield {}, None
        return
    directory.mkdir(parents=True, exist_ok=True)
    reader_fd, writer_fd = os.pipe()
    with (
        os.fdopen(reader_fd, "rb") as reader,
        os.fdopen(writer_fd, "wb") as writer,
        (directory / f"trial-{trial}-engine.jsonl").open("w") as output,
        (directory / f"trial-{trial}-requests.jsonl").open("w") as requests,
    ):

        def drain():
            for line in reader:
                timestamp = time.monotonic_ns()
                try:
                    event = json.loads(line)
                except (ValueError, UnicodeError):
                    event = {"stderr": line.decode(errors="replace").rstrip()}
                output.write(json.dumps({"at_ns": timestamp, "event": event}) + "\n")

        thread = threading.Thread(target=drain)
        thread.start()
        try:
            yield (
                dict(
                    stderr=writer,
                    log_filter="warn,rg_lsp_engine::engine=debug,rg_lsp_server::project_watcher=debug,rg_project::indexing::initial=debug",
                ),
                requests,
            )
        finally:
            writer.close()
            thread.join()


def await_quiet(client, workspace):
    # The native watcher debounces for 300 ms and settles for 600 ms. A single
    # ready status immediately after writing can precede both notifications.
    start = quiet_since = time.monotonic()
    while time.monotonic() - start < 90:
        reply = client(dict(workspace=str(workspace), operation="status"))
        if reply.get("isError"):
            raise RuntimeError(reply)
        status = reply["structuredContent"]
        index = status["indexing"] or {}
        now = time.monotonic()
        if not (
            status["running"] and index.get("quiescent") and index.get("health") == "ok"
        ):
            quiet_since = now
        elif now - quiet_since >= 1.2:
            return
        time.sleep(0.1)
    raise TimeoutError(f"Workspace did not settle: {workspace}")


def run(root, project, bridge, engine, samples, trials, trace_dir=None):
    elapsed = {}

    def measure(label, client, workspace, operation, verify, params):
        start = time.monotonic_ns()
        reply = client(dict(workspace=str(workspace), operation=operation, **params))
        end = time.monotonic_ns()
        duration = (end - start) / 1e6
        if requests is not None:
            requests.write(
                json.dumps(dict(label=label, start_ns=start, end_ns=end)) + "\n"
            )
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
        declaration = (
            workspace / project.dependency / project.definition_file
        ).resolve()
        point = position(declaration, f"pub struct {project.symbol}", project.symbol)
        name_start = {"line": point["line"] - 1, "character": point["column"] - 1}
        name_end = dict(
            name_start, character=name_start["character"] + len(project.symbol)
        )

        def definition(result):
            locations = result if isinstance(result, list) else [result]
            for loc in locations:
                if (
                    not isinstance(loc, dict)
                    or loc.get("uri", loc.get("targetUri")) != declaration.as_uri()
                ):
                    continue
                span = loc.get("targetSelectionRange", loc.get("range", {}))
                if span.get("start") == name_start and span.get("end") == name_end:
                    return True
            return False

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
                options, requests = stack.enter_context(engine_trace(trace_dir, trial))
                client = launch(
                    bridge, engine, tmp / f"runtime-{trial}", stack, **options
                )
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
                cases = ("fixture_only", "dependency_only", "overlap")
                fixture_version = dep_version = 0
                for i in range(samples):
                    for j in range(len(cases)):
                        case = cases[(trial + i + j) % len(cases)]
                        await_quiet(client, workspace)
                        if case != "fixture_only":
                            kind = ("u16", "u32")[dep_version % 2]
                            dep_version += 1
                            save(kind)
                            measure(
                                f"{case}_hover",
                                client,
                                member,
                                "hover",
                                lambda value: kind in str(value),
                                edit_target,
                            )
                        if case != "dependency_only":
                            fixture_version += 1
                            unrelated.write_text(
                                f"pub const VALUE: usize = {fixture_version};\n"
                            )
                        measure(
                            f"{case}_definition",
                            client,
                            workspace,
                            "definition",
                            definition,
                            target,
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
    parser.add_argument(
        "--trace-dir",
        type=Path,
        help="Record timestamped upstream events and matched request windows",
    )
    args = parser.parse_args()
    if min(args.samples, args.trials) < 1:
        parser.error("samples and trials must be positive")
    bridge, engine = args.bridge.resolve(), args.engine.resolve()
    report = dict(
        bridge_sha256=binary_id(bridge),
        engine_sha256=binary_id(engine),
        trace_enabled=args.trace_dir is not None,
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
            timings_ms=run(
                root,
                project,
                bridge,
                engine,
                args.samples,
                args.trials,
                args.trace_dir / name if args.trace_dir else None,
            ),
        )
    args.output.write_text(json.dumps(report, indent=2) + "\n")
