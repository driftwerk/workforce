#!/usr/bin/env bash
# Runs its arguments, reading every 5 seconds the memory they need (anon +
# swap, in MB: page cache, which the kernel can drop, is left out) and
# printing every 30 the latest, the most of all readings and the free disk,
# so a build that runs out of either says so in its own log. The figures are
# the cgroup's: the build's own under held-to-memory.sh, otherwise whatever
# the runner put it in. Only a log: where they can't be read the arguments
# just run, and the exit code is always theirs.
cgroup=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup 2>/dev/null)
most_file=$(mktemp 2>/dev/null) || most_file=/dev/null

log() {
  local most=0 readings=0 anon swap
  while sleep 5 >/dev/null 2>&1; do
    anon=$(awk '$1 == "anon" { print int($2 / 1048576) }' "$cgroup/memory.stat")
    swap=$(awk '{ print int($1 / 1048576) }' "$cgroup/memory.swap.current")
    [ -n "$anon" ] && [ -n "$swap" ] || continue
    [ $((anon + swap)) -le "$most" ] || most=$((anon + swap))
    echo "$most" >"$most_file"
    [ $((++readings % 6)) = 0 ] || continue
    echo "[memory] $(date -u +%T) anon $anon + swap $swap = $((anon + swap)) MB, most $most MB, disk free $(df -Ph . | awk 'NR == 2 { print $4 }')"
  done 2>/dev/null
}

logger=
if [ -r "$cgroup/memory.stat" ] && [ -r "$cgroup/memory.swap.current" ]; then
  log &
  logger=$!
else
  echo "[memory] no figures to read here: running without the log"
fi

"$@"
status=$?

if [ -n "$logger" ]; then
  { kill "$logger" && wait "$logger"; } 2>/dev/null
  most=$(cat "$most_file" 2>/dev/null)
  killed=$(awk '$1 == "oom_kill" { print $2 }' "$cgroup/memory.events" 2>/dev/null)
  echo "[memory] end: most ${most:-unknown} MB, oom_kill ${killed:-unknown}, exit code $status"
fi
[ "$most_file" = /dev/null ] || rm -f "$most_file" 2>/dev/null
exit "$status"
