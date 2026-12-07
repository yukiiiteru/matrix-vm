#!/usr/bin/env bash
set -euo pipefail

if (( EUID != 0 )); then
    printf 'ERROR: Run %s as root.\n' "${0##*/}" >&2
    exit 1
fi

bridge="${BRIDGE_NAME:-matrixbr0}"
subnet="${SUBNET_CIDR:-172.26.0.0/16}"
if ip link show dev "$bridge" >/dev/null 2>&1; then
    if [[ -z $(ip -o link show dev "$bridge" type bridge) ]]; then
        printf 'ERROR: %s exists and is not a bridge.\n' "$bridge" >&2
        exit 1
    fi
    ip link delete dev "$bridge" type bridge
fi

# Check table access before treating failed checks as absent rules or chains.
iptables -w -t nat -S POSTROUTING >/dev/null
iptables -w -S FORWARD >/dev/null
if iptables -w -t nat -C POSTROUTING -s "$subnet" -j MATRIXVM-NAT 2>/dev/null; then
    iptables -w -t nat -D POSTROUTING -s "$subnet" -j MATRIXVM-NAT
fi
if iptables -w -t nat -S MATRIXVM-NAT >/dev/null 2>&1; then
    iptables -w -t nat -F MATRIXVM-NAT
    iptables -w -t nat -X MATRIXVM-NAT
fi
if iptables -w -C FORWARD -j MATRIXVM-FWD 2>/dev/null; then
    iptables -w -D FORWARD -j MATRIXVM-FWD
fi
if iptables -w -S MATRIXVM-FWD >/dev/null 2>&1; then
    iptables -w -F MATRIXVM-FWD
    iptables -w -X MATRIXVM-FWD
fi
if iptables -w -C FORWARD -i "$bridge" -o "$bridge" -j DROP 2>/dev/null; then
    iptables -w -D FORWARD -i "$bridge" -o "$bridge" -j DROP
fi

# IP forwarding is shared by the entire host.
printf '%s has been removed.\n' "$bridge"
