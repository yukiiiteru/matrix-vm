#!/usr/bin/env bash
set -euo pipefail

if (( $# > 1 )); then
    printf 'Usage: %s [data-dir]\n' "${0##*/}" >&2
    exit 2
fi

assets="${1:-${DATA_DIR:-./data}}/assets"
kernel_repo="${KERNEL_REPO:-https://github.com/cloud-hypervisor/linux.git}"
kernel_branch="${KERNEL_BRANCH:-ch-7.2.8}"
build_jobs="${BUILD_JOBS:-$(nproc)}"
build_dir=$(mktemp -d "${TMPDIR:-/tmp}/matrix-vm-kernel.XXXXXX")
image=
trap 'rm -rf -- "$build_dir"; if [[ -n $image ]]; then rm -f -- "$image"; fi' EXIT

git clone --depth 1 --branch "$kernel_branch" "$kernel_repo" "$build_dir/linux"
(
    cd -- "$build_dir/linux"
    make ch_defconfig
    ./scripts/config \
        --enable CONFIG_MISC_FILESYSTEMS \
        --enable CONFIG_EROFS_FS \
        --enable CONFIG_EROFS_FS_XATTR \
        --enable CONFIG_EROFS_FS_ZIP \
        --enable CONFIG_EROFS_FS_ZIP_LZMA \
        --enable CONFIG_EROFS_FS_ZIP_ZSTD
    make olddefconfig
    if ! grep -Fxq CONFIG_EROFS_FS=y .config; then
        printf 'ERROR: CONFIG_EROFS_FS=y is missing after make olddefconfig.\n' >&2
        exit 1
    fi
    KCFLAGS="${KCFLAGS:+$KCFLAGS }-Wa,-mx86-used-note=no" make -j "$build_jobs" bzImage
)

mkdir -p -- "$assets"
image=$(mktemp -- "$assets/.vmlinux.bin.XXXXXX")
install -m 0644 -- "$build_dir/linux/arch/x86/boot/compressed/vmlinux.bin" "$image"
mv -fT -- "$image" "$assets/vmlinux.bin"
printf 'Built %s/vmlinux.bin\n' "$assets"
