# rust-glancer-mcp

A shared Rust host connects MCP clients and shell queries to the same rust-glancer 0.5.2 language server for each Cargo workspace. The MCP server uses the official Rust SDK over stdio. The CLI prints JSON and exits, leaving the indexed workspace available to the next client. Idle engines are reaped after 30 minutes.

## Install

Use Git, native C/C++ build tools, rustup with stable Rust 1.100 or newer, Cargo, and rust-src. The Unix publisher also requires Python 3.8 or newer. From this directory on Linux or macOS, run:

```sh
bash scripts/install.sh "$PWD"
```

The installer verifies the SHA-256 of the upstream 0.5.2 source archive and builds the engine and bridge with their lockfiles. The bundled engine honors the LSP Rust language ID for unconventional filenames and routes documents to the consuming workspace selected by the bridge. The engine uses upstream’s distribution profile, including link-time optimization. Building it adds installation time. If you override the bundled engine with stock v0.5.2 through `RUST_GLANCER_PATH`, extensionless targets and nested dependency routing require the bundled patches. The default command directory is `~/.local/bin`. Set `RUST_GLANCER_BIN_DIR` and `RUST_GLANCER_INSTALL_DIR` to choose different command and installation directories. Generate a standalone installer from a clean checkout with `python3 scripts/package.py --output install-rust-glancer.sh`. Identical binaries reuse their release. Both installers retain the active and previous managed release and skip releases held by running bridge processes. Releases created before lease tracking are preserved.

On x64 Windows, run `./scripts/install.ps1` from PowerShell with a Rust MSVC toolchain. The default command directory is `%LOCALAPPDATA%\rust-glancer-mcp`. The installer registers an on-demand scheduled task for the current user. The Windows installer stages each release in a versioned directory and switches launchers through a shared pointer. Previous releases remain on disk for clients still using them. The Windows host uses a user-restricted named pipe and a job object for each language server. Linux and macOS use private Unix sockets with on-demand startup. On Windows, each client forwards its selected engine to a separate workspace session. Unix clients selecting different engines with `RUST_GLANCER_PATH` use separate hosts. Relative executable paths are resolved from the host’s launch directory. An atomic replacement of the installed bridge selects a new host on the next request, including from an already running MCP client. Hosts from this version check for replacement at least every 30 seconds and drain accepted requests before exiting.

## Query

```sh
rust-glancer-query "$PWD" status
rust-glancer-query "$PWD" operations
rust-glancer-query "$PWD" capabilities
rust-glancer-query "$PWD" definition --file src/lib.rs --line 12 --column 8
```

The primary executable is `rust-glancer-mcp`. Run it with no arguments for MCP over stdio, or use `rust-glancer-mcp query` for a one-shot CLI query. The installer also provides `rust-glancer-query` for shell use. Call its `inspect_rust` tool with the same workspace and operation. A member crate or the workspace root can be the starting directory. Relative file paths are interpreted from that starting directory. For a dependency, pass its absolute source path and the consuming workspace.

A persistent MCP client uses `cargo locate-project --workspace` on its first request from a directory. It can reuse Cargo’s answer for a workspace root or an explicitly listed member, including a member matched by a glob. On reuse it checks ancestor manifests, Cargo configuration, toolchain files and inferred target paths, including both `src/bin/name.rs` and `src/bin/name/main.rs`. It also checks target paths in potential workspace manifests above the caller. Standalone packages, implicit path-dependency members, package workspace redirects, and workspaces with `default-members` take the Cargo path on each request. Packages with only inferred targets under directories such as `src/bin/` also use Cargo on every request. Each one-shot CLI process resolves its workspace through Cargo once.

The `operations` result lists argument names and support reported by the active engine. The `capabilities` result is the original LSP capability object, including its semantic token legend. Other operations return an object with a `result` field. Source coordinates start at one and count UTF-16 code units. Range ends are exclusive. Pass object arguments such as a completion item or formatting options as JSON on the command line. Formatting, rename and code actions return edit previews. The host reads saved files and refreshes open documents on subsequent queries.

The `status` operation resolves the workspace and returns `workspace`, `running`, the most recent upstream `indexing` notification (or null), and the number of `queued` requests waiting for that workspace. It can answer during indexing or a stalled query and leaves a cold language server stopped. `last_request` contains the last request that acquired the engine lock, its success flag, and timings in microseconds for queueing, Cargo, document refresh and LSP requests. `retry_wait_us` measures waits for indexing and retry backoff. `total_us` includes client preparation and host work through completion of the operation. Reply delivery happens after that measurement. Status queries preserve those measurements.

Each host isolates sessions by the client’s Rust toolchain, Cargo build environment and PATH. Before starting an engine, the host confirms Cargo metadata across source discovery and records Rust sources and Cargo inputs in the workspace and local dependency roots reported by Cargo. Before answering discovery or semantic queries it checks graph freshness and synchronizes saved edits, including edits to modules the caller has never opened. Linux uses inotify by default. Unix snapshot validation checks file identity, modification and change times, then re-enumerates the tree if a directory changes. It rereads changed tracked documents and checks open files outside that inventory directly. It skips version-control storage and tagged Cargo build caches. On Windows it checks file identity and change time, with a streaming content digest for filesystems that lack change-time information. It closes previously opened documents that disappear or become unreadable. Invalid UTF-8 in a module can also make upstream analysis of another file in that crate fail until the source is repaired. A Cargo manifest, lockfile, tracked configuration change (including nested and optional Cargo configuration includes) or retargeted local dependency symlink starts a fresh engine before the query is retried. If full offline metadata is unavailable, discovery retries for the configured Cargo build targets, defaulting to the host platform, then queries local path dependencies individually. Cached registry and Git sources must belong to the resolved dependency graph.

Private host requests are limited to 2 MiB and replies to 128 MiB. Each session retains up to 64 recently synchronized Rust documents. Each query has a 90-second budget across workspace resolution, local request and reply transfer, queueing, Cargo, LSP, and retries. Cancelling a queued MCP query removes it from the queue. Cancelling active engine work releases the workspace by terminating that engine generation. The next query starts a fresh engine.

The host reuses a local workspace target from startup metadata for the first fileless or external query. If it cannot read that target, it asks Cargo for alternatives. The host listens for rust-glancer’s indexing status. A healthy, idle engine can answer a symbol miss immediately. Before the first status notification the host retries an empty result once after 75 ms. During reported indexing it uses bounded retries. An empty result while the server still reports indexing returns an incomplete-result error at the retry limit. An explicit upstream response that the document analysis route is still resolving can use the full request budget.

The host uses the same Cargo inventory for local dependency queries and saved-file refresh. Cached Git and registry files must belong to a resolved package. Source discovery follows module declarations, conditional paths and literal `include!` calls from local targets. It evaluates normal and test cfg contexts using compiler flags from the environment and Cargo configuration, and Cargo’s resolved features when available. Build-script output and arbitrary macro expansion require compiler context. While a source file has a syntax error, the bridge keeps its last successfully parsed module edges. A successful edit removes stale edges and closes documents that leave the inventory.

## Verify

Run `cargo test --locked`, `cargo fmt --check`, and `cargo clippy --locked --all-targets -- -D warnings`. With the bridge installed, Python 3 can run the end-to-end fixtures:

```sh
python3 tests/smoke.py /path/to/rust-glancer-mcp /path/to/commands
python3 tests/discovery.py /path/to/rust-glancer-query
python3 tests/workspace_lookup.py /path/to/rust-glancer-mcp
python3 tests/cargo_sessions.py /path/to/rust-glancer-mcp
python3 tests/session.py /path/to/rust-glancer-mcp
python3 tests/host_upgrade.py /path/to/rust-glancer-mcp
python3 tests/install_upgrade.py /path/to/rust-glancer-mcp /path/to/rust-glancer
python3 tests/module_inventory.py /path/to/rust-glancer-mcp /path/to/rust-glancer
python3 tests/source_links.py /path/to/rust-glancer-mcp /path/to/rust-glancer
```

The first test uses the real engine. It starts a temporary workspace, exercises the live operations, checks that concurrent MCP and CLI clients share an engine, and tests recovery after terminating the test language server. On Windows, run it in a test account with the host stopped so the test can own the account's pipe. The second test runs on Unix and uses a partial-provider fixture to check startup after a stale socket, discovery and shutdown. The running bridge and engine require no Python interpreter.

In the Cloud workspace, `python3 scripts/package.py --cloud-tools ../.dev-tools --output ../.dev-tools/install-rust-glancer.sh` regenerates the standalone installer and the bridge payload in the Cloud setup script after a source change.

The session test exercises status while a provider stalls, cancellation before and after dispatch, queue cleanup, and deadline recovery. The [session benchmark](experiments/benchmark_sessions.py) compares release builds on the pinned rust-analyzer checkout with one and 32 open files. It checks every response and records median and p95 latency alongside host timings. [Recorded samples](experiments/session-results.json)

The saved-file freshness benchmark used 40 alternating pairs per case on the same rust-analyzer checkout. Median warm hover latency increased from 5.48 to 8.97 ms with one open file and from 12.90 to 16.64 ms with 32 open files. Median workspace-symbol latency increased from 60.58 to 63.52 ms and from 67.48 to 70.33 ms respectively. Every measured response matched the previous release. [Freshness benchmark samples and host timings](experiments/freshness-results.json)

The workspace lookup test uses real Cargo and counts client lookups while changing the workspace layout. The Linux benchmark in [experiments/benchmark_workspace_lookup.py](experiments/benchmark_workspace_lookup.py) compares two persistent clients against one warm host on the rust-analyzer workspace. Its [recorded samples](experiments/workspace-lookup-results.json) give end-to-end MCP latency in milliseconds.

### Linux filesystem watcher experiment

Build with `cargo build --release --locked --features workspace-watch` and run `target/release/rust-glancer-mcp mcp` to try inotify for workspace lookup. Each eligible cache entry watches existing input files and their parent directories, including the nearest existing parent of any missing input. It watches directory entries for automatic Cargo targets and the presence of nested `main.rs` files. The client drains the kernel queue before reusing the root. A relevant event, a lost watch, a queue overflow, or reaching 30 seconds since registration triggers a fresh Cargo lookup on the next request. If registration fails, the entry uses snapshot validation.

With inferred-target tracking on the rust-analyzer workspace, median lookup validation took 21.8 µs at the root and 37.9 µs at the member with snapshots, and 0.25 µs and 0.27 µs with inotify. The earlier end-to-end experiment measured median savings on warm capability queries of 0.037 ms at the root and 0.051 ms at the member. The default MCP client uses snapshots for Cargo workspace lookup on every platform. Linux inotify can miss memory-mapped writes and changes originating on a remote filesystem. [Paired measurements and raw samples](experiments/workspace-watch-results.json)

To reproduce the end-to-end test, build a release binary with default features, copy it to a separate path, then build the watcher variant. Run `experiments/benchmark_workspace_lookup.py` with the two binary paths as `--old` and `--new`, the rust-analyzer checkout as `--workspace`, rust-glancer 0.5.2 as `--engine`, and `--pairs 200 --fresh-pairs 20 --output run.json`. For isolated validation timings, set `GLANCER_BENCH_WORKSPACE` to the same checkout and run `cargo test --release --features workspace-watch compare_validation_cost -- --ignored --nocapture`.


### Linux source watcher

A standard Linux build uses inotify for semantic queries. Build with `cargo build --release --locked --no-default-features` to use snapshot validation instead. The independent, opt-in `workspace-watch` feature controls Cargo workspace lookup in the MCP client. Both features can be enabled together. When comparing builds, give each host and its clients the same private `XDG_RUNTIME_DIR` and use a separate directory for each build.

The source watcher covers directories and individual file inodes, including writes through hard links. A quiet queue lets the host skip the source tree scan. It still checks applicable configuration outside the watched tree. After a write or an atomic save over a known Rust file, the host re-arms the affected path and validates its file stamp. Directory changes, new or removed Rust files, changes to Cargo inputs, ambiguous watch events and queue overflows trigger a full rescan. Unavailable watches and symlinked Rust files use snapshot validation. macOS and Windows use snapshot validation. The Linux watcher reconciles file stamps and Cargo inputs on the first semantic request after two seconds since the last full check. This bounds staleness for saved changes that advance filesystem metadata without emitting an inotify event, including flushed memory-mapped writes. Source discovery follows declared modules through directory links and detects retargeting. For packages with symlinked target layouts, semantic queries also check for newly inferred Cargo targets, including the first target in a previously empty linked directory. The bridge skips independent nested packages and follows Rust module declarations for external targets. File operations accept explicit out-of-tree Cargo targets as well as Rust sources reached through these directory links or an individual Rust source symlink.


The three-workspace benchmark measured warm end-to-end hover latency in milliseconds. Timing began after each release build returned the reference answer. The harness rotated the three builds through 30 samples per case. All measured hover and workspace-symbol responses matched.

| Workspace | Open files | Previous release | Snapshot build | Source watcher |
| --- | ---: | ---: | ---: | ---: |
| rust-analyzer | 1 | 9.59 | 9.70 | 6.06 |
| rust-analyzer | 32 | 16.76 | 16.68 | 12.93 |
| jpegxl-rs | 1 | 5.51 | 4.26 | 2.96 |
| jpegxl-rs | 22 | 8.26 | 5.66 | 5.00 |
| vapoursynth4-rs | 1 | 2.91 | 2.67 | 2.41 |
| vapoursynth4-rs | 18 | 4.46 | 3.95 | 3.64 |

The benchmark records each checkout revision, source location, raw latency sample and host phase timing. To reproduce a case, pass its source, source root, marker and symbol to the session benchmark along with the three release binaries, engine, workspace, output file and pair count. [Raw samples and p95 timings](experiments/workspace-review-results.json) · [Session benchmark](experiments/benchmark_sessions.py)

The original after-save benchmark used a disposable checkout of rust-analyzer and changed a function’s return type before each caller hover. Every first hover saw the new type across 20 paired in-place saves and 20 paired atomic replacements. Median host refresh time on in-place saves was 4.39 ms with snapshots and 5.12 ms with the watcher. On atomic replacement it was 15.77 ms and 23.80 ms respectively. [After-save samples](experiments/source-edit-results.json) · [Benchmark script](experiments/benchmark_source_edits.py)

A paired run on the same rust-analyzer revision compared both watcher implementations across 20 saves per method. Median host refresh fell from 4.642 to 0.155 ms after in-place writes and from 20.636 to 0.176 ms after atomic replacements. Every first caller hover returned the saved type. [Watcher comparison and end-to-end samples](experiments/incremental-watch-results.json)

### Release workspace benchmark

The release suite uses three pinned upstream checkouts. Rust is the compiler workspace at the repository root. Cargo is measured separately at the revision used by that Rust release.

| Checkout under `--checkouts` | Upstream revision | Member → dependency |
|---|---|---|
| `rust-analyzer` | [aaddfb7](https://github.com/rust-lang/rust-analyzer/tree/aaddfb73fd95f2c0bf001b474dca91ae28bcce3a) | ide → ide-db |
| `cargo` | [c24e106](https://github.com/rust-lang/cargo/tree/c24e1064277fe51ab72011e2612e556ac56addf7) | cargo-test-support → cargo-util |
| `rust` | [Rust 1.89.0](https://github.com/rust-lang/rust/tree/29483883eed69d5fb4db01964cdf2af4d86e9cb2) | rustc_span → rustc_data_structures |

Check out the listed revisions and run `cargo fetch --locked` in each checkout to prepare the offline dependency cache. In Rust, first run `git submodule update --init --depth 1 -- library/backtrace library/stdarch src/tools/cargo`. Use Python 3.11 or newer on Linux or macOS. The runner extracts the pinned Git revisions into a temporary directory for edits. The Rust workload includes the compiler workspace and those three submodules.

```sh
python3 experiments/benchmark_release.py --checkouts /path/to/checkouts \
  --bridge /path/to/rust-glancer-mcp --engine /path/to/rust-glancer \
  --output release-workspaces.json
```

Each trial starts a fresh host and verifies cold and warm cross-crate lookups. For save latency, the runner rotates three cases and waits for the engine to settle before each. The fixture case edits an independent nested crate and immediately requests a definition. The dependency case edits a dependency, verifies the new return type with hover, then requests the same definition. The overlap case adds a fixture edit between that hover and definition. The definition timer excludes the preceding hover. Add `--trace-dir traces` to capture engine events and request windows on the same monotonic clock. Use `--projects rust` to run just the compiler case.

The Linux x86-64 profile used one fresh host per project and five repetitions per case. The table shows median milliseconds for the definition. Fixture-only timing measures the immediate response, which can arrive before the watcher processes the edit. [Profile samples](experiments/release-save-profile.json) · [Engine traces, request windows and analysis script](experiments/release-save-traces.zip) · [Earlier three-host baseline with combined edits](experiments/release-workspaces.json)

| Workspace | Fixture only | Dependency only | Overlap | Overlap engine queue | Overlap definition execution |
|---|---:|---:|---:|---:|---:|
| rust-analyzer | 66 | 385 | 1,477 | 1,428 | 13 |
| Cargo | 41 | 400 | 1,407 | 1,336 | 4 |
| Rust compiler | 124 | 704 | 2,239 | 2,190 | 7 |

Every overlapping definition waited behind a saved-project rebuild. All 15 traces identify the nested fixture as the path that changed mid-rebuild. The engine then waits 600 ms, scans captured inputs for other stale paths, and rebuilds again. Median stale-path scans took 239 ms on rust-analyzer, 187 ms on Cargo, and 263 ms on the Rust compiler. Across completed warm rebuild passes, the interval covering saved-source validation and source-index construction took 173, 198, and 311 ms respectively. The trace measures those two steps together. Dependency-only definitions queued for 339, 336, and 651 ms respectively. Fixture-only definitions recorded zero queue time in every sample. [Retry implementation](https://github.com/rust-glancer/rust-glancer/blob/v0.5.2/crates/lsp/engine/src/engine/project/mod.rs) · [Source validation](https://github.com/rust-glancer/rust-glancer/blob/v0.5.2/crates/engine/source/src/inputs/mod.rs) · [Index construction](https://github.com/rust-glancer/rust-glancer/blob/v0.5.2/crates/engine/project/src/indexing/initial.rs)
