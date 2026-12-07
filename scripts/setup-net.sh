#!/usr/bin/env bash
set -euo pipefail

if (( EUID != 0 )); then
    printf 'ERROR: Run %s as root.\n' "${0##*/}" >&2
    exit 1
fi

bridge="${BRIDGE_NAME:-matrixbr0}"
subnet="${SUBNET_CIDR:-172.26.0.0/16}"
gateway="${GATEWAY_CIDR:-172.26.0.1/16}"
uplink="${UPLINK_DEV:-}"
if [[ -z $uplink ]]; then
    routes=$(ip -4 -o route show default)
    uplink=$(awk '{ for (i = 1; i < NF; i++) if ($i == "dev") { print $(i + 1); exit } }' <<< "$routes")
fi
if [[ -z $uplink || $uplink == "$bridge" ]]; then
    printf 'ERROR: Cannot find an IPv4 default uplink for %s.\n' "$bridge" >&2
    exit 1
fi

if ! ip link show dev "$bridge" >/dev/null 2>&1; then
    ip link add name "$bridge" type bridge
elif [[ -z $(ip -o link show dev "$bridge" type bridge) ]]; then
    printf 'ERROR: %s already exists and is not a bridge.\n' "$bridge" >&2
    exit 1
fi
ip -4 addr replace "$gateway" dev "$bridge"
ip link set dev "$bridge" up

# Dedicated chains let setup replace stale uplink rules and teardown work without a default route.
if ! iptables -w -t nat -S MATRIXVM-NAT >/dev/null 2>&1; then
    iptables -w -t nat -N MATRIXVM-NAT
fi
iptables -w -t nat -F MATRIXVM-NAT
iptables -w -t nat -A MATRIXVM-NAT -o "$uplink" -j MASQUERADE
if ! iptables -w -t nat -C POSTROUTING -s "$subnet" -j MATRIXVM-NAT 2>/dev/null; then
    iptables -w -t nat -A POSTROUTING -s "$subnet" -j MATRIXVM-NAT
fi

if ! iptables -w -S MATRIXVM-FWD >/dev/null 2>&1; then
    iptables -w -N MATRIXVM-FWD
fi
iptables -w -F MATRIXVM-FWD
iptables -w -A MATRIXVM-FWD -i "$bridge" -o "$uplink" -s "$subnet" -j ACCEPT
iptables -w -A MATRIXVM-FWD -i "$uplink" -o "$bridge" -d "$subnet" \
    -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
if ! iptables -w -C FORWARD -j MATRIXVM-FWD 2>/dev/null; then
    iptables -w -I FORWARD -j MATRIXVM-FWD
fi
if ! iptables -w -C FORWARD -i "$bridge" -o "$bridge" -j DROP 2>/dev/null; then
    iptables -w -I FORWARD -i "$bridge" -o "$bridge" -j DROP
fi

sysctl -w net.ipv4.ip_forward=1
printf '%s is ready via %s.\n' "$bridge" "$uplink"
