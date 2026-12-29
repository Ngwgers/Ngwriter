#!/usr/bin/env bash
set -euo pipefail

# Both distributions publish the native development libraries as pkg-config
# capabilities. Their WebKit and SQLite package names differ.
deps=(
  bash binutils ca-certificates coreutils desktop-file-utils gcc git-core
  gzip make pkgconf-pkg-config rpm-build tar
  'pkgconfig(gtk4)' 'pkgconfig(libadwaita-1)' 'pkgconfig(gtk4-layer-shell-0)'
  'pkgconfig(webkitgtk-6.0)' 'pkgconfig(md4c)' 'pkgconfig(md4c-html)'
  'pkgconfig(sqlite3)'
)
case "${1:-}" in
  fedora)
    # Fedora container images can provide curl via curl-minimal.
    command -v curl >/dev/null || deps+=(curl)
    dnf -y --setopt=install_weak_deps=False install "${deps[@]}"
    ;;
  opensuse)
    zypper --non-interactive refresh
    zypper --non-interactive install --no-recommends curl "${deps[@]}"
    ;;
  *)
    echo "Usage: $0 fedora|opensuse" >&2
    exit 2
    ;;
esac
