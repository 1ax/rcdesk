#!/usr/bin/env bash
# Использование: build-deb.sh <каталог с rcdesk-host> <версия> <каталог вывода>
set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "usage: $0 <binary-dir> <version> <out-dir>" >&2
  exit 2
fi
src="$1"
version="$2"
out="$3"
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][A-Za-z0-9.-]+)?$ ]] || {
  echo "invalid Debian version: $version" >&2
  exit 2
}
[[ -x "$src/rcdesk-host" ]] || {
  echo "executable not found: $src/rcdesk-host" >&2
  exit 2
}

root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT
install -Dm755 "$src/rcdesk-host" "$root/usr/bin/rcdesk-host"
install -Dm644 "$script_dir/rcdesk.service" "$root/usr/lib/systemd/user/rcdesk.service"
install -Dm644 "$script_dir/control" "$root/DEBIAN/control"
sed -i "s/^Version:.*/Version: $version/" "$root/DEBIAN/control"

mkdir -p "$out"
dpkg-deb --root-owner-group --build "$root" "$out/rcdesk-linux-x86_64.deb"
