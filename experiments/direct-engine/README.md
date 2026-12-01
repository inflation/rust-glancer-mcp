# Embedded rust-glancer experiment

This Linux prototype implements hover and workspace-symbol lookup against the Rust service in upstream v0.5.2. It uses the production bridge's Unix socket, per-workspace lock, and session host. The installed MCP client performs its usual argument validation, Cargo workspace lookup, IPC, and result serialization for both backends.

The prototype follows one saved Rust document per workspace. It reads the file, advances its revision on change, invalidates the old editor snapshot, and submits a save proposal. Hover uses a position in the new snapshot. Workspace-symbol queries refresh that same tracked file before searching. The probe has no general filesystem watcher. Dependency routing, concurrent editor revisions, capabilities, other providers, and engine crash isolation are outside this experiment.

## Results on Linux x86-64

All four runs returned identical hover contents, UTF-16 ranges, and workspace-symbol records before the edit and after the edited file had been synchronized. The installed host used three processes for one workspace. The prototype used one.

| Measurement | Installed LSP backend | Embedded service |
|---|---:|---:|
| Warm hover at the host, median | 0.950 ms | 0.775 ms |
| Warm symbol search at the host, median | 11.530 ms | 11.987 ms |
| Warm hover through MCP, median | 15.115 ms | 15.892 ms |
| Warm symbol search through MCP, median | 28.319 ms | 29.492 ms |
| First hover through MCP, two runs | 6.06 / 8.13 s | 4.07 / 4.52 s |
| Host tree RSS, two runs | 59.7 / 60.6 MiB | 37.3 / 39.2 MiB |
| Host tree PSS, two runs | 48.0 / 49.0 MiB | 36.5 / 38.3 MiB |

An independent 30-sample measurement of the shared Cargo workspace lookup gave a median of 14.113 ms. The warm MCP measurements show little benefit from changing the engine transport. Reducing repeated workspace lookups is the more promising latency experiment. Embedding merits further testing where startup and memory matter, with larger projects, multiple live workspaces and crash recovery.

The first workspace-symbol request after the on-disk rename returned the old name in both LSP trials. The embedded probe returned the new name in both trials because it explicitly rereads its tracked file on symbol queries. That behavior can also be implemented in the LSP bridge. A file-scoped hover refreshed the installed bridge, after which its full symbol response matched the prototype.

The production engine was the Linux x86-64 release of v0.5.2. The embedded example was built from the v0.5.2 source in release mode using rustc 1.100.1. Warm medians pool 80 observations per operation and route, from two host launches per backend. The first-hover timings include initialization of a fresh workspace session. The OS filesystem cache was shared. RSS includes shared pages in every process; PSS apportions those pages.

## rust-analyzer comparison

The larger fixture was a temporary clone of rust-analyzer at `aaddfb73fd95f2c0bf001b474dca91ae28bcce3a`, with 44 workspace members and 359 locked packages in the resolved graph. The harness hovered over `RootDatabase` inside `AnalysisHost::new` and searched for that type across the workspace. Both backends returned the declaration from `ide-db`. The saved edit moved the hover position by one line and added a matching struct in the same file.

| Linux x86-64 measurement | Installed LSP | Embedded |
|---|---:|---:|
| First successful MCP hover, seconds per launch | 14.36 / 15.32 | 15.78 / 14.62 |
| Warm host hover, median ms | 3.89 | 3.77 |
| Warm host symbol search, median ms | 62.60 | 69.24 |
| Warm MCP hover, median ms | 22.78 | 22.53 |
| Warm MCP symbol search, median ms | 79.34 | 87.33 |
| Settled host tree RSS, MiB per launch | 93.9 / 94.5 | 75.7 / 71.7 |
| Settled host tree PSS, MiB per launch | 82.2 / 82.7 | 74.8 / 70.9 |
| Host tree process count | 3 | 1 |

The installed bridge returned one temporary routing error per cold launch. Its reported timings include the client retry. Both backends returned identical full responses before the edit and after a file-scoped query synchronized the save. On the first workspace-symbol search after saving, LSP returned only the old symbol set in 75–77 ms. The prototype reread the tracked file and included the new struct in 878–1202 ms. Settled memory was sampled after the workload; peak indexing memory was not measured.

Each warm median pools 80 calls across two launches in LSP–embedded–embedded–LSP order. Each launch used its own target directory. Cargo workspace resolution was offline. A separate 30-call sample of `cargo locate-project` had a median of 16.48 ms. The trials support keeping the production LSP backend for latency and targeting workspace lookup for hover. Embedding saved memory on this project; it did not reproduce the small fixture's first-hover improvement.

To reproduce with the command in the next section, add `--rust-analyzer /path/to/checkout` to `compare.py`, set `CARGO_NET_OFFLINE=true` after fetching the pinned dependencies, and use a separate output file. Raw samples and matched responses are in [rust-analyzer-results.json](rust-analyzer-results.json).

## Why the earlier warm-search median differed

The published v0.5.2 engine uses Cargo's `dist` profile, which enables fat link-time optimization and sets one codegen unit. The initial probe used the standard `release` profile. The follow-up built the same probe code both ways and compared them to the shipped LSP over the host socket. Each of 72 rounds issued the same unchanged `RootDatabase` symbol query to all three warmed hosts, one at a time. The order within each round was balanced and shuffled. The second launch reversed host startup order. All replies matched.

| Build | Warm host median | 95th percentile |
|---|---:|---:|
| Shipped LSP | 62.32 ms | 534.98 ms |
| Embedded, release | 64.98 ms | 90.93 ms |
| Embedded, dist | 62.93 ms | 86.74 ms |

The median within-round improvement from changing only the embedded build profile was 3.10 ms. The matched-profile embedded and LSP medians were within 1 ms, and their ordering changed between launches. The larger original gap did not reproduce under this protocol. The intermittent long LSP responses were not profiled. An independent 1,000-iteration read-and-compare microbenchmark on the unchanged 35,761-byte file had a median of 0.0048 ms. Post-save synchronization, which can rebuild analysis state, is a different workload.

For the follow-up, also build `direct_probe` with `--profile dist --target x86_64-unknown-linux-gnu` in the prepared upstream tree. Run `profile_symbols.py` with `--workspace` pointing to the pinned rust-analyzer checkout, `--lsp` to the installed bridge executable, `--release` and `--dist` to the two embedded executables, and `--output` to the desired JSON file. [Paired timings](symbol-profile-results.json)

## Reproduce on Linux

Start with the bridge installed, rust-src available and a **disposable** checkout or unpacked source tree of upstream tag v0.5.2. The preparation script adds a Cargo example and development dependencies to that tree. Run from the bridge source directory:

```sh
upstream=/absolute/path/to/disposable/rust-glancer
experiment=experiments/direct-engine
python3 "$experiment/prepare.py" "$upstream"
cargo build --manifest-path "$upstream/Cargo.toml" --release \
    -p rg_lsp_engine --example direct_probe --features mimalloc-stats
python3 "$experiment/compare.py" --upstream "$upstream" \
    --direct "$upstream/target/release/examples/direct_probe" \
    --baseline /absolute/path/to/installed/rust-glancer-bridge \
    --mcp /absolute/path/to/rust-glancer-mcp --output /tmp/direct-engine-results.json
```

## Measurement

The harness runs the LSP backend, then the embedded backend twice, then LSP again. Each trial uses a fresh host, private runtime directory, and Cargo target directory. All trials use the same absolute workspace path and source contents. The fixture is upstream's three-crate moderate workspace with a small test function appended. Both engines use their normal sysroot discovery and upstream's mimalloc configuration with purge hooks.

Each trial checks the complete JSON results, including coordinates after a non-BMP character. It changes a function's name and return type on disk, requests workspace symbols first, then hovers the edited file and checks workspace symbols again. For each operation and route it times 20 warm calls before and 20 after the edit. Host measurements include a new Unix connection per request. MCP measurements use a persistent client and include Cargo workspace resolution. The harness samples Linux RSS and PSS for the host and all descendants half a second after the warm queries. The separate, identical MCP client is excluded from both totals.

The JSON output contains the raw latency samples, process counts, memory readings, post-edit observations, and the full results that matched across backends. Workspace URIs in the report are normalized after comparison.
