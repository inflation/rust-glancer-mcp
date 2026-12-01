#!/usr/bin/env bash
# Activate a built bridge and engine on the same filesystem.
set -euo pipefail
engine=$1
bridge=$2
dest=${RUST_GLANCER_INSTALL_DIR:-"$HOME/.local/share/rust-glancer-mcp"}
bindir=${RUST_GLANCER_BIN_DIR:-"$HOME/.local/bin"}
mkdir -p "$dest" "$bindir"
dest=$(cd -- "$dest" && pwd -P)
if [[ -n ${RUST_GLANCER_ACTIVATE:-} && $RUST_GLANCER_ACTIVATE != /* ]]; then
    RUST_GLANCER_ACTIVATE="$PWD/$RUST_GLANCER_ACTIVATE"
fi
mkdir -p "$dest/versions"
release=$(mktemp -d "$dest/versions/release.XXXXXXXX")
trap 'rm -rf -- "$release"' EXIT
install -m 755 "$engine" "$release/rust-glancer"
install -m 755 "$bridge" "$release/rust-glancer-mcp"
# Stage links on the same filesystem. Rename the directory symlink itself on Darwin and Linux.
links=$(mktemp -d "$dest/.links.XXXXXXXX")
trap 'rm -rf -- "$links"' EXIT
publish_link() {
    local target=$1 name=$2
    ln -s "$target" "$links/$name"
    if [[ $(uname -s) == Darwin ]]; then
        mv -fh "$links/$name" "$dest/$name"
    else
        mv -Tf "$links/$name" "$dest/$name"
    fi
}
publish_link "versions/${release##*/}" current
publish_link current/rust-glancer-mcp rust-glancer-mcp
publish_link current/rust-glancer rust-glancer
for mode in mcp query; do
    stage=$(mktemp "$bindir/.rust-glancer-$mode.XXXXXXXX")
    {
        echo '#!/usr/bin/env bash'
        echo 'set -euo pipefail'
        if [[ -n ${RUST_GLANCER_ACTIVATE:-} ]]; then printf 'source %q\n' "$RUST_GLANCER_ACTIVATE"; fi
        printf 'default_dir=%q\n' "$dest"
        if [[ $mode == query ]]; then echo 'set -- query "$@"'; fi
        echo 'exec "${RUST_GLANCER_INSTALL_DIR:-$default_dir}/current/rust-glancer-mcp" "$@"'
    } > "$stage"
    chmod 755 "$stage"
    mv -f "$stage" "$bindir/rust-glancer-$mode"
done
# Remove the managed entry point left by an in-place upgrade.
legacy="$dest/rust-glancer-bridge"
if [[ -L $legacy && $(readlink "$legacy") == current/rust-glancer-bridge ]]; then
    rm -- "$legacy"
fi
printf 'Installed %s and %s\n' "$bindir/rust-glancer-mcp" "$bindir/rust-glancer-query"
