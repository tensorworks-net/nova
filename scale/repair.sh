#!/usr/bin/env bash
# Time repair on real nodes with little memory and a slow disk, as with more data than a disk reads in minutes.
#   [BUILD=label] scale/repair.sh NAME path/to/nova-scale path/to/nova-cli [repair options]
# Needs Docker, cgroup v2 and passwordless sudo. SPEED is bytes a second for all members together.
set -euo pipefail
build=${BUILD:-$1} name=nova-repair-$1 scale=$(realpath "$2") cli=$(realpath "$3"); shift 3
work=$(mktemp -d "${WORK:-$HOME}/$name.XXXX")
trap 'docker rm -f "$name" > /dev/null 2>&1 || true; sudo -n rm -rf "$work"' EXIT
disk=$(stat -c %Hd:%Ld "$work")
docker run -d --name "$name" --network none --memory "${MEMORY:-1500m}" --memory-swap "${MEMORY:-1500m}" -e TMPDIR=/work \
    -v "$work:/work" -v "$scale:/nova-scale:ro" -v "$cli:/nova-cli:ro" "${IMAGE:-ubuntu:26.04}" \
    /nova-scale repair --cli /nova-cli --ready-file /work/ready "$@" > /dev/null
while [ ! -e "$work/ready" ] && [ "$(docker inspect -f '{{.State.Running}}' "$name")" = true ]; do sleep 1; done
[ -e "$work/ready" ] || { docker logs "$name"; exit 1; }
group=$(docker inspect -f '{{.Id}}' "$name")
echo "$disk rbps=${SPEED:-40000000}" | sudo -n tee "/sys/fs/cgroup/system.slice/docker-$group.scope/io.max" > /dev/null
docker wait "$name" > /dev/null
# Each record names the build it is about.
docker logs "$name" 2>&1 | sed "s/^{/{\"build\":\"$build\",/"
