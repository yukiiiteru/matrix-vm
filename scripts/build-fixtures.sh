#!/usr/bin/env bash
set -euo pipefail

if (( $# > 1 )); then
    printf 'Usage: %s [data-dir]\n' "${0##*/}" >&2
    exit 2
fi

fixtures="${1:-${DATA_DIR:-./data}}/fixtures"
tasks="$fixtures/tasks"
agents="$fixtures/agents"
busybox=$(command -v busybox) || {
    printf 'ERROR: Install busybox to build the task fixtures.\n' >&2
    exit 1
}

# Copy file contents at the original guest paths, including the ELF interpreter.
interpreter=$(LC_ALL=C readelf -l -- "$busybox" |
    sed -n 's/.*Requesting program interpreter: \([^]]*\)].*/\1/p')
libraries=()
if [[ -n $interpreter ]]; then
    dependencies=$(LC_ALL=C ldd "$busybox")
    if [[ $dependencies == *'=> not found'* ]]; then
        printf 'ERROR: BusyBox has missing shared libraries.\n%s\n' "$dependencies" >&2
        exit 1
    fi
    libraries=("$interpreter")
    while IFS= read -r path; do
        libraries+=("$path")
    done < <(awk '$2 == "=>" && $3 ~ /^\// { print $3 }' <<< "$dependencies")
fi

for task in task-alpha task-beta base-rootfs; do
    root="$tasks/$task"
    install -d -m 0755 -- "$root"/{bin,etc,proc,sys,dev,testbed,opt/agent}
    install -d -m 1777 -- "$root/tmp"
    install -m 0755 -- "$busybox" "$root/bin/busybox"
    for path in "${libraries[@]}"; do
        install -D -m 0755 -- "$path" "$root$path"
    done
    for applet in sh which cat ls echo touch mkdir ping ps env uname mktemp rm wget tar chmod du test; do
        ln -sfnT -- busybox "$root/bin/$applet"
    done

    printf '%s\n' "$task" > "$root/testbed/task.txt"
    cat > "$root/testbed/run.sh" <<'TASK'
#!/bin/sh
exec /bin/cat /testbed/task.txt
TASK
    chmod 0755 -- "$root/testbed/run.sh"
done

printf 'Shared base layer\n' > "$tasks/base-rootfs/testbed/base.txt"
install -d -m 0755 -- "$tasks/task-stacked-delta/testbed"
printf 'task-stacked-delta\n' > "$tasks/task-stacked-delta/testbed/task.txt"
printf 'Top task layer\n' > "$tasks/task-stacked-delta/testbed/delta.txt"

for agent in mock-codex mock-claude; do
    install -d -m 0755 -- "$agents/$agent/bin"
    cat > "$agents/$agent/bin/$agent" <<'AGENT'
#!/bin/sh
set -eu
agent=${0##*/}
printf '%s\n' "$agent"
/bin/ls -la /testbed
/bin/cat /testbed/task.txt
printf '%s completed the task\n' "$agent" > /testbed/result.txt
AGENT
    chmod 0755 -- "$agents/$agent/bin/$agent"
done

printf 'Built offline fixtures under %s\n' "$fixtures"
