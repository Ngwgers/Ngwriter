#!/usr/bin/env bash
set -euo pipefail

target=$1
stage=$(realpath "$2")
out=$3
version=$4
case "$target" in
  fedora) dist=fc45 ;;
  opensuse) dist=tumbleweed ;;
  *) echo "Unsupported RPM target: $target" >&2; exit 2 ;;
esac

spec=$(dirname "$0")/ngwriter.spec
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
NGWRITER_STAGE="$stage" rpmbuild -bb \
  --define "_topdir $work" \
  --define "ngwriter_version $version" \
  --define "ngwriter_dist $dist" \
  "$spec"

shopt -s nullglob
packages=("$work"/RPMS/*/ngwriter-"$version"-1."$dist".*.rpm)
if (( ${#packages[@]} != 1 )); then
  echo "Expected one Ngwriter RPM for $target" >&2
  exit 1
fi
rpm -qpl "${packages[0]}"
rpm -qpR "${packages[0]}"
mkdir -p "$out"
install -m 0644 "${packages[0]}" "$out/"
