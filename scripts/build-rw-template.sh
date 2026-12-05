#!/usr/bin/env bash
set -euo pipefail

if (( $# > 1 )); then
    printf 'Usage: %s [data-dir]\n' "${0##*/}" >&2
    exit 2
fi

assets="${1:-${DATA_DIR:-./data}}/assets"
mkdir -p -- "$assets"
image=$(mktemp -- "$assets/.template-rw.ext4.XXXXXX")
trap 'rm -f -- "$image"' EXIT

truncate -s 2G -- "$image"
mkfs.ext4 -F -q -O ^has_journal "$image"
mv -fT -- "$image" "$assets/template-rw.ext4"
printf 'Built %s/template-rw.ext4\n' "$assets"
