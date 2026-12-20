#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin" "$work/out"
printf '#!/bin/sh\nexit 0\n' > "$work/bin/rcdesk-host"
chmod +x "$work/bin/rcdesk-host"

bash "$script_dir/build-deb.sh" "$work/bin" 1.2.3 "$work/out"
package="$work/out/rcdesk-linux-x86_64.deb"
[[ -f "$package" ]]
dpkg-deb --field "$package" Package | grep -qx rcdesk
dpkg-deb --field "$package" Version | grep -qx 1.2.3
dpkg-deb --field "$package" Architecture | grep -qx amd64
dpkg-deb --field "$package" Depends | grep -q systemd

dpkg-deb --extract "$package" "$work/root"
[[ -x "$work/root/usr/bin/rcdesk-host" ]]
[[ -f "$work/root/usr/lib/systemd/user/rcdesk.service" ]]
grep -q '^ExecStart="/usr/bin/rcdesk-host" serve --server wss://rcdesk.app/ws$' \
  "$work/root/usr/lib/systemd/user/rcdesk.service"
grep -q '^WantedBy=default.target$' "$work/root/usr/lib/systemd/user/rcdesk.service"

if bash "$script_dir/build-deb.sh" "$work/bin" 'bad version' "$work/out" 2>/dev/null; then
  echo 'invalid version was accepted' >&2
  exit 1
fi

echo 'ok: Debian package metadata, files, modes and validation'
