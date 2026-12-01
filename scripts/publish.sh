#!/usr/bin/env bash
set -euo pipefail
exec python3 "$(dirname -- "$0")/publish.py" "$1" "$2" \
    "${RUST_GLANCER_INSTALL_DIR:-$HOME/.local/share/rust-glancer-mcp}" \
    "${RUST_GLANCER_BIN_DIR:-$HOME/.local/bin}"
