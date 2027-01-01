#!/usr/bin/env bash
# held-to-memory.sh for a job that runs in a container, which has neither sudo
# nor systemd: holds the whole container to the runner's memory less 3 GB,
# anything beyond that going to swap. Only with the swap of
# .github/actions/swap to spill into: held without it, a build that fits today
# could be killed. Needs a privileged container in the host's cgroup
# namespace. Fails, having changed nothing, where it can't.
set -euo pipefail
grep -q '^/mnt/build\.swap[[:space:]]' /proc/swaps
own=$(sed -n 's/^0:://p' /proc/self/cgroup)
# Never the root: a limit there would be the whole machine's.
[ -n "$own" ] && [ "$own" != / ]
total_mb=$(($(awk '/^MemTotal:/ { print $2 }' /proc/meminfo) / 1024))
echo "$((total_mb - 3072))M" >"/sys/fs/cgroup$own/memory.max"
echo "Swap added: $own is held to $((total_mb - 3072)) MB."
