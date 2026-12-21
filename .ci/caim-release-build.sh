#!/usr/bin/env bash
# The files of a caim release, made by the release run (`cidr release build`;
# the tests ran on the commit): a source tarball of the cai-m library crate,
# named caim-v<version>.tar.gz. No binary is shipped — caim is a library
# consumed by corbet-ai/cai. The version and the output directory come from
# the release run; promotion adds SHA256SUMS.
set -euo pipefail
umask 022
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$root" archive HEAD | tar -x -C "$work"
cd "$work"
export CARGO_TARGET_DIR="$work/target"
# The runner slot's cache profile sets CARGO_INCREMENTAL=1, which lays the code out differently: the release is never incremental.
export CARGO_INCREMENTAL=0

grep -q "^version = \"$CIDR_RELEASE_VERSION\"$" "$work/Cargo.toml" || { echo "Cargo.toml does not say version $CIDR_RELEASE_VERSION" >&2; exit 1; }
cargo build --locked --release

# Every shipped source file is asserted, and every asserted file exists.
for f in Cargo.toml Cargo.lock src/lib.rs src/data.rs src/kinds.rs src/order.rs tests/matching.rs tests/common/mod.rs; do
  [ -f "$work/$f" ] || { echo "release tree is missing $f" >&2; exit 1; }
done

tar --sort=name --owner=0 --group=0 --numeric-owner -cf - \
  Cargo.toml Cargo.lock README.md .gitignore .ci \
  src tests \
  | gzip -9 -n > "$CIDR_RELEASE_DIR/caim-v${CIDR_RELEASE_VERSION}.tar.gz"

entries=$(tar -tzf "$CIDR_RELEASE_DIR/caim-v${CIDR_RELEASE_VERSION}.tar.gz")
for f in Cargo.toml Cargo.lock src/lib.rs src/data.rs src/kinds.rs src/order.rs tests/matching.rs tests/common/mod.rs; do
  printf '%s\n' "$entries" | grep -qx "$f" || { echo "tarball is missing $f" >&2; exit 1; }
done
case "$entries" in
  /*) echo "tarball holds an absolute-path entry" >&2; exit 1 ;;
esac
if tar -xzOf "$CIDR_RELEASE_DIR/caim-v${CIDR_RELEASE_VERSION}.tar.gz" Cargo.toml | grep -qF "$work"; then
  echo "a build path is left in the tarball Cargo.toml" >&2
  exit 1
fi
