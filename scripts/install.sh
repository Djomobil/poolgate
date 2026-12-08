#!/bin/sh
# Installs the poolgate command for the current user on Linux or macOS (x86_64 or arm64),
# from the release archives of https://github.com/Djomobil/poolgate.
#
#   curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | sh
#
# Settings, all optional, read from the environment:
#   POOLGATE_INSTALL_VERSION   release to install, e.g. 0.2.0 or v0.2.0 (default: the latest)
#   POOLGATE_INSTALL_DIR       folder for the program (default: ~/.local/bin)
#   POOLGATE_INSTALL_BASE_URL  where the release files are fetched from: a URL or a local
#                              folder holding them (for mirrors and tests)
#
# The archive is checked against its published SHA-256 before it is unpacked. No root rights
# are needed, nothing outside the two folders below is changed, and running the script again
# upgrades in place. Licence notices go to ~/.local/share/doc/poolgate (or under
# $XDG_DATA_HOME). The only program run after the download is `poolgate --version`.

set -eu

REPO="Djomobil/poolgate"
BIN="poolgate"

say() { printf '%s\n' "$*"; }
die() {
  printf 'poolgate install: %s\n' "$*" >&2
  exit 1
}

version="${POOLGATE_INSTALL_VERSION:-latest}"
case "$version" in
  latest | v*) ;;
  *) version="v$version" ;;
esac
case "$version" in
  latest) ;;
  v[0-9]*.[0-9]*.[0-9]*) ;;
  *) die "POOLGATE_INSTALL_VERSION must look like 0.2.0 or v0.2.0, not '$version'" ;;
esac

[ -n "${HOME:-}" ] || die "HOME is not set"
dir="${POOLGATE_INSTALL_DIR:-$HOME/.local/bin}"
docdir="${XDG_DATA_HOME:-$HOME/.local/share}/doc/$BIN"

os=$(uname -s)
arch=$(uname -m)
case "$os" in
  Linux) suffix=unknown-linux-musl ;;
  Darwin) suffix=apple-darwin ;;
  MINGW* | MSYS* | CYGWIN* | Windows_NT)
    die "this is Windows: in PowerShell run  irm https://github.com/$REPO/releases/latest/download/install.ps1 | iex" ;;
  *) die "no prebuilt $BIN for $os; build it from source (see https://github.com/$REPO)" ;;
esac
case "$arch" in
  x86_64 | amd64) cpu=x86_64 ;;
  aarch64 | arm64) cpu=aarch64 ;;
  *) die "no prebuilt $BIN for the processor $arch on $os; build it from source (see https://github.com/$REPO)" ;;
esac
# A shell running under Rosetta reports x86_64 on an Apple silicon Mac: take the native build.
if [ "$suffix" = apple-darwin ] && [ "$cpu" = x86_64 ] &&
  [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
  cpu=aarch64
fi
archive="$BIN-$cpu-$suffix.tar.gz"

if [ -n "${POOLGATE_INSTALL_BASE_URL:-}" ]; then
  base="${POOLGATE_INSTALL_BASE_URL%/}"
elif [ "$version" = latest ]; then
  base="https://github.com/$REPO/releases/latest/download"
else
  base="https://github.com/$REPO/releases/download/$version"
fi

# fetch NAME DEST: copies one release file from $base. Downloads from an https:// address
# may not be redirected to anything but https.
case "$base" in
  https://*) proto="=https" ;;
  *) proto="all" ;;
esac
if [ -d "$base" ]; then
  fetch() { cp "$base/$1" "$2"; }
elif command -v curl >/dev/null 2>&1; then
  fetch() { curl --proto "$proto" --proto-redir "$proto" --tlsv1.2 -fsSL --retry 3 -o "$2" "$base/$1"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q -O "$2" "$base/$1"; }
else
  die "curl or wget is needed to download $BIN"
fi

if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
else
  die "sha256sum or shasum is needed to check the download"
fi
command -v tar >/dev/null 2>&1 || die "tar is needed to unpack $archive"

tmp=$(mktemp -d 2>/dev/null || mktemp -d -t poolgate-install)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM

say "Downloading $archive ($version) from $base"
fetch "$archive" "$tmp/$archive" || die "could not download $base/$archive"
fetch "$archive.sha256" "$tmp/$archive.sha256" || die "could not download $base/$archive.sha256"

expected=$(cut -d ' ' -f 1 <"$tmp/$archive.sha256" | head -n 1 | tr 'A-F' 'a-f')
actual=$(sha256 "$tmp/$archive")
case "$expected" in
  "" | *[!0-9a-f]*) die "$archive.sha256 does not hold a SHA-256 checksum; nothing was installed" ;;
esac
if [ "$expected" != "$actual" ]; then
  die "checksum mismatch for $archive (expected $expected, got $actual); nothing was installed"
fi
say "Checksum verified: $actual"

mkdir "$tmp/unpacked"
tar -xzf "$tmp/$archive" -C "$tmp/unpacked" || die "could not unpack $archive"
[ -f "$tmp/unpacked/$BIN" ] || die "$archive does not contain $BIN"

mkdir -p "$dir" || die "could not create $dir"
# Copy next to the target, then rename over it: a poolgate that is running keeps its old
# file, and the next start uses the new one.
cp "$tmp/unpacked/$BIN" "$dir/.$BIN.new"
chmod 755 "$dir/.$BIN.new"
mv -f "$dir/.$BIN.new" "$dir/$BIN"

mkdir -p "$docdir"
for f in LICENSE-MIT LICENSE-APACHE THIRD-PARTY-LICENSES.html; do
  if [ -f "$tmp/unpacked/$f" ]; then
    cp "$tmp/unpacked/$f" "$docdir/$f"
  fi
done

installed=$("$dir/$BIN" --version) || die "$dir/$BIN was installed but does not run on this system"
say ""
say "Installed $installed in $dir/$BIN"
say "Licence notices: $docdir"

case ":${PATH:-}:" in
  *":$dir:"*) run="$BIN" ;;
  *)
    run="$dir/$BIN"
    say ""
    say "$dir is not on your PATH. To run $BIN by name, add this line to your shell"
    say "start-up file (~/.profile, ~/.bashrc or ~/.zshrc) and open a new terminal:"
    say "  export PATH=\"$dir:\$PATH\""
    ;;
esac
say ""
say "Next, connect this computer to your poolgate server:"
say "  $run setup"
say "or paste the complete command shown by the server's web UI when you create this computer's key."
