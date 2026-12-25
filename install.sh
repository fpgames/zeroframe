#!/bin/sh
# Install or update ZeroFrame on macOS (Apple silicon):
#   curl -fsSL https://raw.githubusercontent.com/fpgames/zeroframe/main/install.sh | sh
# ZEROFRAME_INSTALL_DIR chooses another folder, ZEROFRAME_VERSION another version (e.g. v0.1.13).
set -eu

repo="https://github.com/fpgames/zeroframe"
dir="${ZEROFRAME_INSTALL_DIR:-$HOME/.local/bin}"
version="${ZEROFRAME_VERSION:-latest}"
file="zeroframe-macos-arm64.tar.gz"

fail() { echo "zeroframe: $1" >&2; exit 1; }

case "$(uname -s)" in
  Darwin) ;;
  MINGW* | MSYS* | CYGWIN*) fail "on Windows run this in PowerShell: irm https://raw.githubusercontent.com/fpgames/zeroframe/main/install.ps1 | iex" ;;
  *) fail "there is no build for $(uname -s) yet" ;;
esac
# A shell running under Rosetta reports x86_64 on Apple silicon.
if [ "$(uname -m)" != "arm64" ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" != "1" ]; then
  fail "there is no build for Intel Macs; build it from source: $repo"
fi

if [ "$version" = latest ]; then base="$repo/releases/latest/download"; else base="$repo/releases/download/$version"; fi
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "Downloading ZeroFrame ($version)..."
curl -fsSL "$base/$file" -o "$tmp/$file" || fail "download failed: $base/$file"
curl -fsSL "$base/SHA256SUMS.txt" -o "$tmp/SHA256SUMS.txt" || fail "download failed: $base/SHA256SUMS.txt"
wanted="$(awk -v f="$file" '$2 == f { print $1 }' "$tmp/SHA256SUMS.txt")"
got="$(shasum -a 256 "$tmp/$file" | awk '{ print $1 }')"
[ -n "$wanted" ] && [ "$wanted" = "$got" ] || fail "the download is damaged (checksum differs); nothing was installed"

tar -xzf "$tmp/$file" -C "$tmp"
mkdir -p "$dir"
# Replaced in one step, so that a running ZeroFrame keeps its own file.
cp "$tmp/zeroframe-macos-arm64/zeroframe" "$dir/.zeroframe.new"
chmod 755 "$dir/.zeroframe.new"
mv -f "$dir/.zeroframe.new" "$dir/zeroframe"

echo "Installed $("$dir/zeroframe" --version) in $dir"
case ":$PATH:" in
  *":$dir:"*) run=zeroframe ;;
  *)
    run="$dir/zeroframe"
    echo "To call it as \`zeroframe\`, add this line to ~/.zshrc:  export PATH=\"$dir:\$PATH\""
    ;;
esac
echo "Next: $run setup            (adds it to the AI agents on this computer)"
echo "Permissions: $run doctor --fix  (prompts for Screen Recording & Accessibility once)"
