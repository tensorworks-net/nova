#!/usr/bin/env bash
# Two subnets joined by a router that also runs the seed. Build nova-cli and nova-scale in release mode first.
set -eu
target=${CARGO_TARGET_DIR:-target}/release
SCALE=$(realpath "$target/nova-scale") CLI=$(realpath "$target/nova-cli")
export SCALE CLI
unshare -Urnm --propagation private bash -se <<'PRIVATE'
set -eu
mount -t tmpfs tmpfs /run
ip link set lo up
for peer in publisher reader; do
    case "$peer" in
        publisher) subnet=192.0.2 ;;
        reader) subnet=198.51.100 ;;
    esac
    ip netns add "$peer"
    ip link add "$peer" type veth peer name inside netns "$peer"
    ip addr add "$subnet.1/24" dev "$peer"
    ip link set "$peer" multicast off up
    ip -n "$peer" link set lo up
    ip -n "$peer" link set inside multicast off up
    ip -n "$peer" addr add "$subnet.2/24" dev inside
    ip -n "$peer" route add default via "$subnet.1"
done
echo 1 >/proc/sys/net/ipv4/ip_forward
"$SCALE" routed --cli "$CLI"
PRIVATE
