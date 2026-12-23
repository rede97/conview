#!/usr/bin/env bash
# Run from the ConView root in Git Bash. Input is a local, trusted ReConsole
# host archive and its independently verified SHA-256, never a 'latest' URL.
set -euo pipefail
if [[ $# != 2 || ! $2 =~ ^[a-fA-F0-9]{64}$ ]]; then
    echo 'Usage: bash tools/package.sh /path/to/reconsole-tty-windows-{x64,arm64}.zip SHA256' >&2
    exit 2
fi
case ${1##*/} in
    reconsole-tty-windows-x64.zip)   arch=x64; target=x86_64-pc-windows-msvc; machine=8664 ;;
    reconsole-tty-windows-arm64.zip) arch=arm64; target=aarch64-pc-windows-msvc; machine=aa64 ;;
    *) echo 'Expected a ReConsole Windows TTY host ZIP, not a ConPTY release.' >&2; exit 2 ;;
esac
mkdir -p target/dist
work=$(mktemp -d target/package.XXXXXX)
trap 'rm -rf "$work"' EXIT
cp -- "$1" "$work/host.zip"
printf '%s  %s\n' "$2" "$work/host.zip" | sha256sum --check
bsdtar="${SYSTEMROOT:-$SystemRoot}/System32/tar.exe"
for file in OpenConsole.exe LICENSE-Microsoft-Terminal; do
    "$bsdtar" -xOf "$work/host.zip" "$file" > "$work/$file"
    test -s "$work/$file"
done
# Check the PE machine, not just the archive name.
pe=$(od -An -tu4 -j60 -N4 "$work/OpenConsole.exe")
if [[ $(od -An -tx2 -j"$((pe+4))" -N2 "$work/OpenConsole.exe" | tr -d ' ') != "$machine" ]]; then
    echo "OpenConsole.exe does not match $arch" >&2
    exit 1
fi
cargo build --release --locked --target "$target" --target-dir target
cp "target/$target/release/conview.exe" LICENSE LICENSE-Apache-2.0 NOTICE "$work/"
zip=conview-windows-$arch.zip
"$bsdtar" -a -cf "$work/$zip" -C "$work" conview.exe OpenConsole.exe LICENSE-Microsoft-Terminal LICENSE LICENSE-Apache-2.0 NOTICE
mv "$work/$zip" "target/dist/$zip"
sha256sum "target/dist/$zip"
