#!/usr/bin/env bash
set -euo pipefail

fail() {
    printf 'ERROR: %s\n' "$*" >&2
    exit 1
}

[[ $(uname -m) == x86_64 ]] || fail 'Stage 0 requires an x86_64 host.'

while read -r command package; do
    command -v "$command" >/dev/null || fail "Missing $command. Install $package."
done <<'DEPENDENCIES'
cloud-hypervisor the Cloud Hypervisor v55.0 static release
ch-remote the ch-remote v55.0 static release
rustc the Rust toolchain
cargo the Rust toolchain
mkfs.erofs erofs-utils
mkfs.ext4 e2fsprogs
debugfs e2fsprogs
cpio cpio
gzip gzip
ip iproute2
bridge iproute2
iptables iptables
sysctl procps
git git
gcc build-essential
g++ build-essential
make build-essential
ld binutils
as binutils
readelf binutils
flex flex
bison bison
bc bc
curl curl
jq jq
getcap libcap2-bin
busybox busybox
ldd libc-bin
DEPENDENCIES

for vmm_tool in cloud-hypervisor ch-remote; do
    tool_path=$(command -v "$vmm_tool")
    version=$("$tool_path" --version) || fail "Cannot run $vmm_tool."
    [[ $version == "$vmm_tool v55.0" ]] || fail "Found $version. Install $vmm_tool v55.0."

    elf_info=$(LC_ALL=C readelf -l -d -- "$tool_path") || fail "Cannot inspect $tool_path."
    if grep -Eq 'INTERP|\(NEEDED\)' <<< "$elf_info"; then
        fail "Install the static v55.0 release of $vmm_tool."
    fi
done

capabilities=$(getcap "$(readlink -f "$(command -v cloud-hypervisor)")")
[[ $capabilities == *' cap_net_admin=ep' ]] ||
    fail 'Set cap_net_admin+ep on the cloud-hypervisor binary with setcap.'

target=x86_64-unknown-linux-musl
target_libdir=$(rustc --print target-libdir --target "$target") ||
    fail "Install the Rust target with rustup target add $target."
shopt -s nullglob
target_std=("$target_libdir"/libstd-*.rlib)
(( ${#target_std[@]} > 0 )) || fail "Run rustup target add $target."

printf '#include <libelf.h>\n' | gcc -E -x c - >/dev/null ||
    fail 'Install libelf-dev.'
printf '#include <openssl/ssl.h>\n' | gcc -E -x c - >/dev/null ||
    fail 'Install libssl-dev.'

[[ -c /dev/kvm ]] || fail '/dev/kvm is missing. Enable hardware virtualization and load the KVM module.'
if ! ( : <> /dev/kvm ) 2>/dev/null; then
    fail 'Cannot open /dev/kvm for reading and writing. Check KVM group membership and device permissions.'
fi

printf 'Stage 0 host dependencies are ready.\n'
