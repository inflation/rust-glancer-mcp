#!/usr/bin/env bash
# Called with the directory containing the Rust crate.
set -euo pipefail
src=$(cd -- "$1" && pwd -P)
case "$(uname -s)/$(uname -m)" in
    Linux/x86_64) target=x86_64-unknown-linux-gnu ;;
    Linux/aarch64) target=aarch64-unknown-linux-gnu ;;
    Darwin/arm64) target=aarch64-apple-darwin ;;
    Darwin/x86_64) target=x86_64-apple-darwin ;;
    *) echo "Unsupported engine target: $(uname -sm)" >&2; exit 1 ;;
esac
python3 -c 'import sys; sys.exit("Python 3.8 or newer is required for installation" if sys.version_info < (3, 8) else 0)'
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
if [[ ! -d "$(rustc --print sysroot)/lib/rustlib/src/rust/library" ]]; then rustup component add rust-src; fi
hash=f54bfc2b7777edf80cdf363c9f40051419192a58b73a079adfaed34f313c7eec
curl -fsSL --retry 2 "https://codeload.github.com/rust-glancer/rust-glancer/tar.gz/refs/tags/v0.5.2" -o "$scratch/engine.tar.gz"
if command -v sha256sum >/dev/null; then checksum=(sha256sum); else checksum=(shasum -a 256); fi
(cd "$scratch" && printf '%s  engine.tar.gz\n' "$hash" | "${checksum[@]}" -c -)
mkdir "$scratch/engine"
tar -xzf "$scratch/engine.tar.gz" -C "$scratch/engine" --strip-components=1
(cd "$scratch/engine" && git apply "$src/scripts/rust-language-id.patch" && cargo +stable build --profile dist --locked -p rust-glancer --target "$target" --target-dir "$scratch/target")
engine="$scratch/target/$target/dist/rust-glancer"
test "$("$engine" --version)" = 'rust-glancer 0.5.2'
cargo build --manifest-path "$src/Cargo.toml" --release --locked --target "$target" --target-dir "$scratch/target"
bridge="$scratch/target/$target/release/rust-glancer-mcp"
"$bridge" --help >/dev/null
bash "$src/scripts/publish.sh" "$engine" "$bridge"
