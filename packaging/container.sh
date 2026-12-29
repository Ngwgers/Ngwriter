#!/usr/bin/env bash
set -euo pipefail
[[ ${NGWRITER_IN_CONTAINER:-} == 1 && $EUID == 0 ]] || exit 1
case "$1" in
  arch)
    pacman -Syu --noconfirm --needed base-devel git ca-certificates curl \
      desktop-file-utils gtk4-layer-shell libadwaita webkitgtk-6.0 md4c sqlite
    ;;
  debian|ubuntu) bash packaging/install-deb-deps.sh "$1" ;;
  fedora|opensuse) bash packaging/install-rpm-deps.sh "$1" ;;
  *) exit 2 ;;
esac
curl --proto '=https' --tlsv1.2 --retry 3 -fsSL https://sh.rustup.rs -o /tmp/rustup-init.sh
sh /tmp/rustup-init.sh -y --profile minimal --default-toolchain stable --no-modify-path
export PATH="$HOME/.cargo/bin:$PATH"
bash packaging/build.sh "$1"
