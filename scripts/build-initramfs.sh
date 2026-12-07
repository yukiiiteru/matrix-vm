#!/usr/bin/env bash
set -euo pipefail

if (( $# > 2 )); then
    printf 'Usage: %s [init-binary] [output-cpio-gz]\n' "${0##*/}" >&2
    exit 2
fi

init="${1:-target/x86_64-unknown-linux-musl/release/matrix-guest-agent}"
output="${2:-${DATA_DIR:-./data}/assets/initramfs.cpio.gz}"
staging=$(mktemp -d "${TMPDIR:-/tmp}/matrix-vm-initramfs.XXXXXX")
archive=
trap 'rm -rf -- "$staging"; if [[ -n $archive ]]; then rm -f -- "$archive"; fi' EXIT

root="$staging/root"
install -d -m 0755 -- "$root" "$root"/{proc,sys,dev,etc,mnt,mnt/{task,rw,sandbox},opt,opt/agent}
install -m 0755 -- "$init" "$root/init"
mkdir -p -- "$(dirname -- "$output")"
archive=$(mktemp -- "$output.XXXXXX")
(
    cd -- "$root"
    find . -print0 | cpio --null -o -H newc --owner=0:0 --quiet | gzip -n -9
) > "$archive"
mv -fT -- "$archive" "$output"
printf 'Built %s\n' "$output"
