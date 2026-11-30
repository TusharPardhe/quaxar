#!/bin/bash
# Samples one node's process and disk use every INTERVAL seconds into a CSV.
# Usage: resource_sampler.sh <rippled|quaxar> <out.csv> [interval_s] [duration_s]
# Columns: utc, rss_kb, cpu_ticks, read_bytes, write_bytes, store_bytes,
#          store_detail, disk_used_kb, disk_util_pct, io_psi_some_avg10
set -u
KIND=${1:?rippled|quaxar}
OUT=${2:?out.csv}
INTERVAL=${3:-30}
DURATION=${4:-7200}

if [ "$KIND" = rippled ]; then
  PID=$(pgrep -x xrpld-main)
  STORE=/var/lib/xrpld/db/nudb
  MOUNT=/var/lib/xrpld
  DEV=nvme0n1
else
  PID=$(systemctl show -p MainPID --value quaxar)
  STORE=/srv/quaxar/rippled/db/fjall
  MOUNT=/srv/quaxar
  DEV=nvme1n1
fi

disk_ticks() { awk -v d="$DEV" '$3==d {print $13}' /proc/diskstats; }

echo "utc,rss_kb,cpu_ticks,read_bytes,write_bytes,store_bytes,store_detail,disk_used_kb,disk_util_pct,io_psi_some_avg10" > "$OUT"
end=$(( $(date +%s) + DURATION ))
prev_ticks=$(disk_ticks); prev_t=$(date +%s%N)
while [ "$(date +%s)" -lt "$end" ]; do
  sleep "$INTERVAL"
  now_ticks=$(disk_ticks); now_t=$(date +%s%N)
  util=$(( (now_ticks - prev_ticks) * 10000000000 / (now_t - prev_t) ))  # percent x100
  prev_ticks=$now_ticks; prev_t=$now_t
  rss=$(awk '/^VmRSS/ {print $2}' /proc/$PID/status)
  cpu=$(awk '{print $14+$15}' /proc/$PID/stat)
  io=$(sudo awk '/^read_bytes/ {r=$2} /^write_bytes/ {w=$2} END {print r","w}' /proc/$PID/io)
  if [ "$KIND" = rippled ]; then
    detail=$(sudo sh -c "du -sb $STORE/*" | awk '{n=split($2,p,"/"); printf "%s=%s;", p[n], $1}')
  else
    detail=$(sudo sh -c "du -sb $STORE/keyspaces; du -cb $STORE/*.jnl | tail -1" | awk 'NR==1 {printf "keyspaces=%s;", $1} NR==2 {printf "journals=%s;", $1}')
  fi
  store=$(sudo du -sb "$STORE" | awk '{print $1}')
  used=$(df -k --output=used "$MOUNT" | tail -1 | tr -d ' ')
  psi=$(awk '/^some/ {split($2,a,"="); print a[2]}' /proc/pressure/io)
  echo "$(date -u +%FT%TZ),$rss,$cpu,$io,$store,$detail,$used,$(printf '%d.%02d' $(( util / 100 )) $(( util % 100 ))),$psi" >> "$OUT"
done
