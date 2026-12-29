#!/usr/bin/env bash
set -euo pipefail
stage=$2
out=$3
version=$4
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cp packaging/PKGBUILD "$work/"
cp -R "$stage" "$work/payload"
cd "$work"
builder=()
if (( EUID == 0 )); then
  chown -R nobody "$work"
  builder=(runuser -u nobody -- env HOME="$work")
fi
"${builder[@]}" env NGWRITER_VERSION="$version" PKGDEST="$work" PKGEXT=.pkg.tar.zst \
  makepkg --noconfirm --nosign
package="$work/ngwriter-$version-1-$(uname -m).pkg.tar.zst"
pacman -Qip "$package"
install -m644 "$package" "$out/"
