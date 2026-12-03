#!/bin/sh
set -eu

# Downloads the latest natter release binary for this platform and installs it.
# Override the destination with NATTER_BIN_DIR (default: ~/.local/bin).

repo="paddo/natter"
bin="natter"

os=$(uname -s)
arch=$(uname -m)
case "$os" in
  Darwin) os="apple-darwin" ;;
  Linux) os="unknown-linux-gnu" ;;
  *) echo "natter: unsupported OS: $os" >&2; exit 1 ;;
esac
case "$arch" in
  arm64 | aarch64) arch="aarch64" ;;
  x86_64 | amd64) arch="x86_64" ;;
  *) echo "natter: unsupported architecture: $arch" >&2; exit 1 ;;
esac
# Linux releases ship x86_64 only.
if [ "$os" = "unknown-linux-gnu" ] && [ "$arch" != "x86_64" ]; then
  echo "natter: no prebuilt Linux binary for $arch; install with 'cargo install natter'" >&2
  exit 1
fi
target="${arch}-${os}"

tag=$(curl -fsSL "https://api.github.com/repos/${repo}/releases/latest" \
  | grep '"tag_name"' | head -1 | sed -E 's/.*"tag_name": *"([^"]+)".*/\1/')
if [ -z "${tag:-}" ]; then
  echo "natter: could not find the latest release" >&2
  exit 1
fi

url="https://github.com/${repo}/releases/download/${tag}/${bin}-${target}.tar.gz"
dir="${NATTER_BIN_DIR:-$HOME/.local/bin}"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

echo "natter: downloading ${tag} for ${target}"
curl -fsSL "$url" | tar xz -C "$tmp"
mkdir -p "$dir"
install -m 0755 "${tmp}/${bin}" "${dir}/${bin}"
echo "natter: installed to ${dir}/${bin}"
case ":${PATH}:" in
  *":${dir}:"*) ;;
  *) echo "natter: add ${dir} to your PATH" >&2 ;;
esac
