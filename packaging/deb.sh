#!/usr/bin/env bash
set -euo pipefail

case "$1" in
  debian) revision=1+deb13 ;;
  ubuntu) revision=1ubuntu26.04 ;;
  *) echo "Expected debian or ubuntu" >&2; exit 1 ;;
esac
stage=$2
mkdir -p "$3"
out=$(realpath "$3")
version=$4-$revision
arch=$(dpkg --print-architecture)
work=$(mktemp -d)
work=$(realpath "$work")
trap 'rm -rf -- "$work"' EXIT
package=debian/ngwriter

mkdir -p "$work/$package"
cp -a "$stage/." "$work/$package/"
cd "$work"
install -Dm644 "$package/usr/share/licenses/ngwriter/LICENSE" \
  "$package/usr/share/doc/ngwriter/copyright"

# Derive ABI dependencies from the binary and the target distribution's
# symbols database. Git and timeout are started as separate processes.
cat > debian/control <<'CONTROL'
Source: ngwriter
Section: editors
Priority: optional
Maintainer: Ngwgers <Ngwgers@users.noreply.github.com>

Package: ngwriter
Architecture: any
Description: Tiny, focused note-taking app for Ngwg
CONTROL
deps=$(dpkg-shlibdeps -O "$package/usr/bin/ngwriter")
[[ $deps == shlibs:Depends=?* ]] || { echo "Missing shared library dependencies" >&2; exit 1; }
install -d -m755 "$package/DEBIAN"
cat > "$package/DEBIAN/control" <<CONTROL
Package: ngwriter
Version: $version
Section: editors
Priority: optional
Architecture: $arch
Maintainer: Ngwgers <Ngwgers@users.noreply.github.com>
Homepage: https://github.com/Ngwgers/Ngwriter
Installed-Size: $(du -sk "$package" | cut -f1)
Depends: ${deps#shlibs:Depends=}, adwaita-icon-theme, coreutils, git
Recommends: xdg-desktop-portal
Description: Tiny, focused note-taking app for Ngwg
 Capture quick notes, edit Markdown posts, and sync Ngwg projects with Git.
CONTROL
file="ngwriter_${version}_${arch}.deb"
dpkg-deb --root-owner-group --build "$package" "$file"
dpkg-deb --info "$file"
mv -f -- "$file" "$out/"
