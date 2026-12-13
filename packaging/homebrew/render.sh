#!/bin/sh
# Prints the Homebrew formula for one release.
#
#   render.sh VERSION SHA256SUMS
#
# VERSION is the version without the leading "v". SHA256SUMS is the output of sha256sum
# over the release tarballs (chordin-<target>.tar.gz).
set -eu

version=$1
sums=$2
template=$(dirname "$0")/chordin.rb.in

sum() {
  value=$(awk -v f="chordin-$1.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "$sums")
  if [ -z "$value" ]; then
    echo "render.sh: no checksum for chordin-$1.tar.gz in $sums" >&2
    exit 1
  fi
  echo "$value"
}

mac_arm=$(sum aarch64-apple-darwin)
linux_arm=$(sum aarch64-unknown-linux-musl)
linux_intel=$(sum x86_64-unknown-linux-musl)

sed -e "s/@VERSION@/$version/" \
    -e "s/@SHA256_AARCH64_APPLE_DARWIN@/$mac_arm/" \
    -e "s/@SHA256_AARCH64_UNKNOWN_LINUX_MUSL@/$linux_arm/" \
    -e "s/@SHA256_X86_64_UNKNOWN_LINUX_MUSL@/$linux_intel/" \
    -e '/^#$/,/^# checksums, and the result goes to/d' \
    "$template"
