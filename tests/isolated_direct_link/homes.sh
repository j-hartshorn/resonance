#!/bin/sh
# Builds two homes behind separate routers in network namespaces.
# Usage: homes.sh <minter-router> <joiner-router>, each friendly, double, or strict.
set -eu

INTERNET=198.51.100

connect() { # <namespace> <interface> <address> <peer-namespace> <peer-interface> <peer-address>
    ip link add "$2" netns "$1" type veth peer name "$5" netns "$4"
    ip -n "$1" address add "$3" broadcast + dev "$2"
    ip -n "$4" address add "$6" broadcast + dev "$5"
    ip -n "$1" link set "$2" up
    ip -n "$4" link set "$5" up
}

new_namespace() {
    ip netns add "$1"
    ip -n "$1" link set lo up
    ip netns exec "$1" sysctl -qw net.ipv4.ip_forward="$2"
}

make_router() { # <namespace> <masquerade-options>
    ip netns exec "$1" sysctl -qw \
        net.netfilter.nf_conntrack_udp_timeout=30 \
        net.netfilter.nf_conntrack_udp_timeout_stream=30
    ip netns exec "$1" iptables -P INPUT DROP
    ip netns exec "$1" iptables -P FORWARD DROP
    ip netns exec "$1" iptables -A FORWARD -i outside -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
    # Private addresses never cross the internet, and a home router drops them silently.
    ip netns exec "$1" iptables -A FORWARD -i inside -d 10.0.0.0/8 -j DROP
    ip netns exec "$1" iptables -A FORWARD -i inside -j ACCEPT
    # shellcheck disable=SC2086
    ip netns exec "$1" iptables -t nat -A POSTROUTING -o outside -j MASQUERADE $2
}

# Moves a home to a new public address, as when a guest changes network.
if [ "${1:-}" = move ]; then # move <home> <number>
    moved=$INTERNET.$((110 + $3))
    ip -n "$2-router" address flush dev outside
    ip -n "$2-router" address add "$moved/32" dev outside
    ip -n net route add "$moved/32" dev "$2"
    ip -n "$2-router" route add "$INTERNET.0/24" via "$INTERNET.$3" dev outside onlink
    ip netns exec "$2-router" conntrack -F
    exit
fi

make_home() { # <name> <number> <kind>
    router=$1-router
    options=
    if [ "$3" = strict ]; then options=--random-fully; fi
    new_namespace "$1" 0
    new_namespace "$router" 1
    connect net "$1" "$INTERNET.$2/32" "$router" outside "$INTERNET.1$2/32"
    ip -n net route add "$INTERNET.1$2/32" dev "$1"
    ip -n "$router" route add "$INTERNET.0/24" via "$INTERNET.$2" dev outside onlink
    # Forwarded to the drop rule below, so dialling another home's private address times out.
    ip -n "$router" route add 10.0.0.0/8 via "$INTERNET.$2" dev outside onlink
    make_router "$router" "$options"
    if [ "$3" = double ]; then
        inner=$1-inner
        new_namespace "$inner" 1
        connect "$router" inside "10.$2.0.1/24" "$inner" outside "10.$2.0.2/24"
        ip -n "$inner" route add default via "10.$2.0.1"
        make_router "$inner" ""
        connect "$inner" inside "10.$2.1.1/24" "$1" eth0 "10.$2.1.2/24"
        ip -n "$1" route add default via "10.$2.1.1"
    else
        connect "$router" inside "10.$2.0.1/24" "$1" eth0 "10.$2.0.2/24"
        ip -n "$1" route add default via "10.$2.0.1"
    fi
}

new_namespace net 1
make_home minter 11 "$1"
make_home joiner 12 "$2"
ip -n net address add "$INTERNET.5/32" dev lo
ip netns exec joiner socat TCP-LISTEN:9,fork,reuseaddr SYSTEM:true &
exec ip netns exec net turnserver -n --stun-only --no-cli --log-file stdout \
    --listening-ip "$INTERNET.5" --listening-port 3478
