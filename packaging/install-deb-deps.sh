#!/usr/bin/env bash
set -euo pipefail

case "${1:-}" in
  debian|ubuntu) ;;
  *) echo "Expected debian or ubuntu" >&2; exit 1 ;;
esac

export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends \
  bash binutils build-essential ca-certificates coreutils curl desktop-file-utils \
  dpkg-dev git gzip pkg-config tar \
  libadwaita-1-dev libgtk-4-dev libgtk4-layer-shell-dev \
  libmd4c-dev libmd4c-html0-dev libsqlite3-dev libwebkitgtk-6.0-dev
