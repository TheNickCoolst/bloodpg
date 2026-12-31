#!/bin/sh
# Install the Blood toolchain this repository is built with into DIR, for CI and the container image.
#   install-blood.sh DIR
set -eu
ver=0.0.25
sha=0c5e90877eda2a174500dbe02f37b35b0c5e771a7e60919b3eb42cb517fd7e84
[ "$(uname -sm)" = "Linux x86_64" ] || { echo "only for Linux x86_64" >&2; exit 1; }
dir=$1
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
curl -fsSL --retry 3 -o "$tmp/blood.tar.gz" "https://github.com/anomalyco/blood/releases/download/v$ver/blood-$ver-linux-x86_64.tar.gz"
echo "$sha  $tmp/blood.tar.gz" | sha256sum -c -
mkdir -p "$dir"
tar -xzf "$tmp/blood.tar.gz" -C "$dir"
"$dir/blood" --version
