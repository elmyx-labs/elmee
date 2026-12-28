#!/bin/sh
# Installs the elmee binary from GitHub Releases, checked against the release's SHA256SUMS.
set -eu

REPO=elmyx-labs/elmee
BIN_DIR=${ELMEE_INSTALL_DIR:-$HOME/.local/bin}
VERSION=${ELMEE_INSTALL_VERSION:-latest}

usage() {
	cat <<EOF
Usage: install.sh

Installs elmee into \$ELMEE_INSTALL_DIR (default ~/.local/bin).
\$ELMEE_INSTALL_VERSION picks a release tag such as v0.3.6 (default: latest).
EOF
}

fail() {
	echo "install.sh: $*" >&2
	exit 1
}

for arg in "$@"; do
	case $arg in
	-h | --help) usage && exit 0 ;;
	*) usage >&2 && exit 2 ;;
	esac
done

case $(uname -s) in
Linux) os=unknown-linux-musl ;;
Darwin) os=apple-darwin ;;
*) fail "no prebuilt binary for $(uname -s); elmee runs on Unix (macOS and Linux)" ;;
esac
case $(uname -m) in
x86_64 | amd64) arch=x86_64 ;;
arm64 | aarch64) arch=aarch64 ;;
*) fail "no prebuilt binary for $(uname -m); see https://github.com/$REPO#install" ;;
esac
target=$arch-$os
asset=elmee-$target.tar.gz
if [ "$VERSION" = latest ]; then
	base=https://github.com/$REPO/releases/latest/download
else
	base=https://github.com/$REPO/releases/download/$VERSION
fi

fetch() {
	if command -v curl >/dev/null 2>&1; then
		curl -fsSL -o "$2" "$1"
	else
		wget -qO "$2" "$1"
	fi
}

sha256() {
	if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

if ! fetch "$base/$asset" "$tmp/$asset" || ! fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS"; then
	cat >&2 <<EOF
install.sh: no prebuilt elmee for $target at $base (no network, or no such release).
Build it from source instead (Rust 1.89 or newer, https://rustup.rs):
  cargo install --locked --git https://github.com/$REPO elmee
EOF
	exit 1
fi
expected=$(awk -v asset="$asset" '$2 == asset { print $1 }' "$tmp/SHA256SUMS")
[ -n "$expected" ] && [ "$expected" = "$(sha256 "$tmp/$asset")" ] || fail "checksum mismatch for $asset"

tar -xzf "$tmp/$asset" -C "$tmp"
[ -f "$tmp/elmee" ] || fail "missing elmee binary in $asset"
mkdir -p "$BIN_DIR"
candidate=$(mktemp "$BIN_DIR/.elmee.XXXXXX")
trap 'rm -rf "$tmp"; rm -f "$candidate"' EXIT
cp "$tmp/elmee" "$candidate"
chmod 755 "$candidate"
build=$("$candidate" --version) || fail "could not run elmee from $asset"
mv -f "$candidate" "$BIN_DIR/elmee"
echo "Installed $build to $BIN_DIR"
case :$PATH: in
*:"$BIN_DIR":*) ;;
*) echo "Add $BIN_DIR to your PATH: export PATH=\"$BIN_DIR:\$PATH\"" ;;
esac
