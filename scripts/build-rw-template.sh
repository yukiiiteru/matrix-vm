#!/usr/bin/env bash
set -euo pipefail

if (( $# > 2 )); then
    printf 'Usage: %s [data-dir] [size]\n' "${0##*/}" >&2
    exit 2
fi

assets="${1:-${DATA_DIR:-./data}}/assets"
disk_size="${2:-${RW_DISK_SIZE:-2G}}"
mkdir -p -- "$assets"
image=$(mktemp -- "$assets/.template-rw.ext4.XXXXXX")
trap 'rm -f -- "$image"' EXIT

truncate -s "$disk_size" -- "$image"
mkfs.ext4 -F -q -O ^has_journal "$image"
mv -fT -- "$image" "$assets/template-rw.ext4"
printf 'Built %s/template-rw.ext4\n' "$assets"
