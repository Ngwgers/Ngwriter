#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
source /etc/os-release
target=${1:-}
if [[ $# != 1 ]]; then
  echo "Usage: cargo build-{arch,deb,debian,ubuntu,rpm,fedora,opensuse}" >&2
  exit 2
fi
case "$target" in
  deb) if [[ $ID == ubuntu ]]; then target=ubuntu; else target=debian; fi ;;
  rpm) if [[ $ID == opensuse-tumbleweed ]]; then target=opensuse; else target=fedora; fi ;;
esac
native=false
case "$target" in
  arch)
    image=docker.io/library/archlinux:base
    [[ $ID == arch ]] && native=true ;;
  debian)
    image=docker.io/library/debian:13
    [[ $ID == debian && ${VERSION_ID:-} == 13 ]] && native=true ;;
  ubuntu)
    image=docker.io/library/ubuntu:26.04
    [[ $ID == ubuntu && ${VERSION_ID:-} == 26.04 ]] && native=true ;;
  fedora)
    image=registry.fedoraproject.org/fedora:45
    [[ $ID == fedora && ${VERSION_ID:-} == 45 ]] && native=true ;;
  opensuse)
    image=registry.opensuse.org/opensuse/tumbleweed:latest
    [[ $ID == opensuse-tumbleweed ]] && native=true ;;
  *) echo "Unknown package target: $target" >&2; exit 2 ;;
esac

out=${NGWRITER_OUT:-"$PWD/dist"}
mkdir -p "$out"
out=$(realpath "$out")
if [[ $native != true || -n ${NGWRITER_CONTAINER:-} ]]; then
  if [[ ${NGWRITER_IN_CONTAINER:-} == 1 ]]; then
    echo "Unexpected distribution in $image ($ID ${VERSION_ID:-})" >&2
    exit 1
  fi
  engine=${NGWRITER_CONTAINER:-}
  if [[ -z $engine ]]; then
    engine=$(command -v podman || command -v docker || true)
  fi
  if [[ -z $engine ]]; then
    echo "Build on $target or install Podman or Docker to use $image." >&2
    exit 1
  fi
  # Only expose release inputs to the container, never the checkout's .git.
  work=$(mktemp -d)
  trap 'rm -rf -- "$work"' EXIT
  mkdir -p "$work/source/packaging" "$work/packages"
  cp -R Cargo.toml Cargo.lock build.rs LICENSE README.md data src "$work/source/"
  cp packaging/*.sh packaging/PKGBUILD packaging/ngwriter.spec "$work/source/packaging/"
  "$engine" run --rm -v "$work/source:/project:ro,Z" -v "$work/packages:/out:Z" \
    -w /project -e NGWRITER_IN_CONTAINER=1 -e NGWRITER_OUT=/out \
    -e CARGO_TARGET_DIR=/tmp/target -e NGWRITER_TEST \
    "$image" bash packaging/container.sh "$target"
  cp "$work/packages/"* "$out/"
  exit 0
fi

version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' Cargo.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || exit 1
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$PWD/target"}
if [[ ${NGWRITER_TEST:-0} == 1 ]]; then
  cargo test --locked
fi
cargo build --release --locked
binary="$CARGO_TARGET_DIR/release/ngwriter"
[[ $("$binary" --version) == "Ngwriter $version" ]]
desktop-file-validate data/org.ngwriter.Ngwriter.desktop

temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT
stage="$temp/stage"
install -Dm755 "$binary" "$stage/usr/bin/ngwriter"
strip --strip-unneeded "$stage/usr/bin/ngwriter"
install -Dm644 data/org.ngwriter.Ngwriter.desktop -t "$stage/usr/share/applications"
install -Dm644 LICENSE -t "$stage/usr/share/licenses/ngwriter"
install -Dm644 README.md data/ngwriter.yaml -t "$stage/usr/share/doc/ngwriter"
case "$target" in
  arch) format=arch ;;
  debian|ubuntu) format=deb ;;
  fedora|opensuse) format=rpm ;;
esac
bash "packaging/$format.sh" "$target" "$stage" "$out" "$version"
