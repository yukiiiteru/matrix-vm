#!/usr/bin/env bash
set -euo pipefail

if (( $# > 1 )); then
    printf 'Usage: %s [data-dir]\n' "${0##*/}" >&2
    exit 2
fi

kernel="${1:-${DATA_DIR:-./data}}/assets/vmlinux.bin"
if [[ ! -s $kernel ]]; then
    printf 'ERROR: Missing kernel %s. Build it with scripts/build-kernel.sh.\n' "$kernel" >&2
    exit 1
fi

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
work_dir=$(mktemp -d "${TMPDIR:-/tmp}/matrix-vm-smoke.XXXXXX")
trap 'rm -rf -- "$work_dir"' EXIT

cat > "$work_dir/init.c" <<'SMOKE_INIT'
#include <stdbool.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <unistd.h>

static bool check_filesystems(void)
{
    const char *required[] = {"erofs", "overlay", "ext4"};
    bool found[sizeof(required) / sizeof(required[0])] = {false};
    char line[128];

    if (mount("proc", "/proc", "proc", 0, NULL) < 0) {
        perror("FAIL: mount /proc");
        return false;
    }
    FILE *filesystems = fopen("/proc/filesystems", "r");
    if (!filesystems) {
        perror("FAIL: open /proc/filesystems");
        return false;
    }

    while (fgets(line, sizeof(line), filesystems)) {
        char first[64], second[64];
        int fields = sscanf(line, "%63s %63s", first, second);
        if (fields < 1)
            continue;
        const char *name = fields == 2 ? second : first;
        for (size_t i = 0; i < sizeof(found) / sizeof(found[0]); ++i) {
            if (strcmp(name, required[i]) == 0)
                found[i] = true;
        }
    }
    bool passed = !ferror(filesystems);
    if (!passed)
        perror("FAIL: read /proc/filesystems");
    fclose(filesystems);

    for (size_t i = 0; i < sizeof(found) / sizeof(found[0]); ++i) {
        printf("%s: %s\n", found[i] ? "PASS" : "FAIL", required[i]);
        passed = passed && found[i];
    }
    return passed;
}

int main(void)
{
    if (check_filesystems())
        puts("PASS: Stage 0");
    fflush(stdout);

    reboot(RB_POWER_OFF);
    perror("FAIL: power off");
    for (;;)
        pause();
}
SMOKE_INIT

gcc -static -Os -Wall -Wextra -o "$work_dir/init" "$work_dir/init.c"
"$script_dir/build-initramfs.sh" "$work_dir/init" "$work_dir/initramfs.cpio.gz"

serial_log="$work_dir/serial.log"
ch_bin="${CH_BIN:-cloud-hypervisor}"
smoke_timeout="${SMOKE_TIMEOUT:-60s}"
smoke_vcpus="${SMOKE_VCPUS:-1}"
smoke_mem="${SMOKE_MEM:-256M}"
status=0
timeout --kill-after=5s "$smoke_timeout" "$ch_bin" \
    --kernel "$kernel" \
    --initramfs "$work_dir/initramfs.cpio.gz" \
    --cmdline 'console=ttyS0 rdinit=/init' \
    --cpus "boot=$smoke_vcpus" --memory "size=$smoke_mem" \
    --serial "file=$serial_log" --console off \
    --guest-shutdown-action exit-vmm || status=$?

if [[ -f $serial_log ]]; then
    cat -- "$serial_log"
fi
if (( status != 0 )); then
    printf 'ERROR: Cloud Hypervisor did not exit cleanly (status %s).\n' "$status" >&2
    exit 1
fi
if [[ ! -f $serial_log ]] || ! grep -Eq $'^PASS: Stage 0\r?$' "$serial_log"; then
    printf 'ERROR: The guest did not pass the Stage 0 filesystem checks.\n' >&2
    exit 1
fi
