#!/usr/bin/env bash
# Managed by Steam Frame 6 GHz Tool. Do not edit in place.
set -euo pipefail
export PATH=/usr/bin:/bin
export LC_ALL=C
umask 077

state_dir=$(dirname -- "$0")
state_file=$state_dir/regdom-watch.attempts
log_dir=$state_dir/logs
log_file=$log_dir/watcher.log
log_limit=131072
health_interval=1800

append_log() (
  local line=$1 size=0 file slot
  [[ -d $log_dir && ! -L $log_dir ]] || return 1
  exec 8<"$log_dir" || return 1
  flock -w 5 -x 8 || return 1
  for file in "$log_file" "$log_file.1" "$log_file.2" "$log_file.3"; do
    [[ ! -L $file ]] || return 1
    if [[ -e $file ]]; then
      [[ -f $file ]] || return 1
      size=$(wc -c < "$file") || return 1
      # Drop an oversized file instead of promoting it into the rotation.
      if (( size > log_limit )); then rm -f -- "$file" || return 1; fi
    fi
  done
  size=0
  if [[ -f $log_file ]]; then size=$(wc -c < "$log_file") || return 1; fi
  if (( ${#line} + 1 > log_limit )); then return 1; fi
  if (( size + ${#line} + 1 > log_limit )); then
    rm -f -- "$log_file.3" || return 1
    for slot in 2 1; do
      if [[ -f $log_file.$slot ]]; then
        mv -f -- "$log_file.$slot" "$log_file.$((slot + 1))" || return 1
      fi
    done
    mv -f -- "$log_file" "$log_file.1" || return 1
  fi
  printf '%s\n' "$line" >> "$log_file"
)

log() {
  local level=$1 message=$2 stamp=
  if ! stamp=$(date -u +%Y-%m-%dT%H:%M:%SZ) || ! append_log "$stamp [$level] $message"; then
    printf '%s [%s] %s (watcher log write failed)\n' "$stamp" "$level" "$message" >&2
  fi
}

reg_state() {
  local state
  state=$(iw reg get) || return 1
  awk '
    /^global$/ { section = "global" }
    /^phy#/ { section = ($0 ~ /^phy#0([[:space:]]|$)/ ? "phy0" : "other") }
    /^[[:space:]]*country [A-Z0-9][A-Z0-9]:/ {
      if (section == "global") global = substr($2, 1, 2)
      if (section == "phy0") phy0 = substr($2, 1, 2)
    }
    END {
      if (global == "" || phy0 == "") exit 1
      print global, phy0
    }
  ' <<< "$state"
}

reserve_attempt() (
  local now stamp oldest_attempt=0 last_attempt=0 attempts=0 recent='' tmp="$state_file.tmp"
  exec 9>"$state_file.lock" || return 3
  flock -w 5 -x 9 || return 3
  now=$(date +%s) || return 3
  if [[ -e "$state_file" ]]; then
    [[ -f "$state_file" && -s "$state_file" ]] || return 3
    while IFS= read -r stamp || [[ -n $stamp ]]; do
      [[ $stamp =~ ^[1-9][0-9]{0,11}$ ]] || return 3
      if (( now - stamp < 3600 )); then
        recent+="$stamp"$'\n'
        attempts=$((attempts + 1))
        if (( oldest_attempt == 0 || stamp < oldest_attempt )); then oldest_attempt=$stamp; fi
        if (( stamp > last_attempt )); then last_attempt=$stamp; fi
      fi
    done < "$state_file" || return 3
  fi
  if (( attempts >= 3 )); then
    printf '%s\n' "$((oldest_attempt + 3600 - now))"
    return 2
  fi
  if (( now - last_attempt < 5 )); then
    printf '%s\n' "$((last_attempt + 5 - now))"
    return 1
  fi
  # Record the attempt before writing. A restart must also count failed or interrupted writes.
  printf '%s%s\n' "$recent" "$now" > "$tmp" && mv -f -- "$tmp" "$state_file" || return 3
)

warned=0
read_warned=0
healthy=0
retry_at=0
reservation_failures=0
repair() {
  local periodic=${1:-0} state delay status
  if ! state=$(reg_state); then
    healthy=0
    retry_at=$((SECONDS + 5))
    if (( periodic )); then
      log WARN 'Periodic check could not read both regulatory regions.'
      read_warned=1
    elif (( read_warned == 0 )); then
      log WARN 'Could not read both regulatory regions; no write requested.'
      read_warned=1
    fi
    return 0
  fi
  read_warned=0
  if [[ $state == 'US US' ]]; then
    if (( periodic )); then
      log INFO 'Periodic check verified: global=US phy#0=US.'
    elif (( healthy == 0 )); then
      log INFO 'Regulatory state verified: global=US phy#0=US.'
    fi
    healthy=1
    retry_at=0
    warned=0
    reservation_failures=0
    return 0
  fi
  healthy=0
  if (( periodic )); then
    log WARN "Periodic check found a mismatch: global=${state% *} phy#0=${state#* }."
    reservation_failures=0
  fi
  if delay=$(reserve_attempt); then
    warned=0
    reservation_failures=0
    retry_at=$((SECONDS + 5))
  else
    status=$?
    if (( status == 1 || status == 2 )); then
      reservation_failures=0
      retry_at=$((SECONDS + delay))
      if (( status == 2 && warned == 0 )); then
        log WARN "Repair rate limited: global=${state% *} phy#0=${state#* }; retry in ${delay}s."
        warned=1
      fi
    else
      if (( reservation_failures == 0 )); then
        log ERROR 'Could not reserve a regulatory write attempt; no write requested.'
      fi
      if (( reservation_failures < 3 )); then
        reservation_failures=$((reservation_failures + 1))
        retry_at=$((SECONDS + 5 * reservation_failures))
      else
        retry_at=0
      fi
    fi
    return 0
  fi
  log INFO "Requesting US: global=${state% *} phy#0=${state#* }."
  if ! iw reg set US; then
    log ERROR 'Could not request US regulatory state.'
    return 0
  fi
  sleep 1
  if ! state=$(reg_state); then
    log ERROR 'US was requested but the regulatory regions could not be read back.'
  elif [[ $state == 'US US' ]]; then
    retry_at=0
    healthy=1
    log INFO 'US repair verified: global=US phy#0=US.'
  else
    log WARN "US readback differs: global=${state% *} phy#0=${state#* }."
  fi
}

listen_events() {
  # iw event has no readiness message. Subscribe directly and signal only after
  # the kernel accepts membership in the nl80211 regulatory multicast group.
  exec python3 -I -u -c '
import os
import socket
import struct
import sys

NETLINK_GENERIC = 16
SOL_NETLINK = 270
NETLINK_ADD_MEMBERSHIP = 1
GENL_ID_CTRL = 0x10
NLM_F_REQUEST = 1
NLMSG_ERROR = 2
CTRL_CMD_GETFAMILY = 3
CTRL_ATTR_FAMILY_NAME = 2
CTRL_ATTR_MCAST_GROUPS = 7
CTRL_ATTR_MCAST_GRP_NAME = 1
CTRL_ATTR_MCAST_GRP_ID = 2
HEADER = struct.Struct("=IHHII")
ATTR = struct.Struct("=HH")


def attributes(data):
    while data:
        length, kind = ATTR.unpack_from(data)
        if not ATTR.size <= length <= len(data):
            raise RuntimeError("Invalid netlink attribute length")
        yield kind & 0x3fff, data[ATTR.size:length]
        data = data[(length + 3) & ~3:]


def event_groups(sock):
    family = b"nl80211\0"
    request = struct.pack("=BBH", CTRL_CMD_GETFAMILY, 1, 0)
    request += ATTR.pack(ATTR.size + len(family), CTRL_ATTR_FAMILY_NAME) + family
    sock.sendto(HEADER.pack(HEADER.size + len(request), GENL_ID_CTRL, NLM_F_REQUEST, 1, 0)
                + request, (0, 0))
    reply, sender = sock.recvfrom(65536)
    length, kind, _, sequence, _ = HEADER.unpack_from(reply)
    if sender[0] != 0 or sequence != 1 or not HEADER.size + 4 <= length <= len(reply):
        raise RuntimeError("Invalid generic netlink family reply")
    if kind == NLMSG_ERROR:
        error = -struct.unpack_from("=i", reply, HEADER.size)[0]
        raise OSError(error, os.strerror(error))
    if kind != GENL_ID_CTRL:
        raise RuntimeError("Unexpected generic netlink family reply")
    fields = dict(attributes(reply[HEADER.size + 4:length]))
    groups = {}
    for _, group in attributes(fields.get(CTRL_ATTR_MCAST_GROUPS, b"")):
        group_fields = dict(attributes(group))
        name = group_fields[CTRL_ATTR_MCAST_GRP_NAME].rstrip(b"\0")
        groups[name] = struct.unpack("=I", group_fields[CTRL_ATTR_MCAST_GRP_ID])[0]
    return groups


with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, NETLINK_GENERIC) as sock:
    sock.bind((0, 0))
    sock.settimeout(5)
    groups = event_groups(sock)
    if b"regulatory" not in groups:
        raise RuntimeError("nl80211 regulatory multicast group not found")
    # Preserve the WLAN events that also triggered checks under iw event.
    for name in (b"regulatory", b"config", b"scan", b"mlme", b"vendor"):
        if name in groups:
            sock.setsockopt(SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, groups[name])
    if sys.argv[1:] == ["--check-listener"]:
        sys.exit(0)
    sock.setblocking(True)
    print("READY")
    while True:
        _, sender = sock.recvfrom(65536)
        if sender[0] == 0:
            print("change")
' "$@"
}

if [[ ${1:-} == --check-listener ]]; then
  listen_events --check-listener
fi

boot_id=unknown
if [[ -r /proc/sys/kernel/random/boot_id ]]; then
  IFS= read -r boot_id < /proc/sys/kernel/random/boot_id || boot_id=unknown
fi
log INFO "Watcher starting (boot ID $boot_id)."
# A cold-plugged phy can appear after systemd starts this service.
for ((i = 0; i < 30; i++)); do
  if iw phy phy0 info >/dev/null 2>&1; then break; fi
  sleep 1
done
if (( i == 30 )); then
  log ERROR 'phy#0 was not detected during startup.'
  exit 1
fi
# Open the event stream before the initial check to avoid missing startup changes.
exec 7< <(listen_events)
listener_pid=$!
trap 'kill "$listener_pid" 2>/dev/null || true; wait "$listener_pid" 2>/dev/null || true' EXIT
if ! IFS= read -r -t 7 ready <&7 || [[ $ready != READY ]]; then
  log ERROR 'Could not subscribe to regulatory events.'
  exit 1
fi
if ! systemd-notify --ready; then
  log ERROR 'Could not report event listener readiness to systemd.'
  exit 1
fi
log INFO 'Monitoring regulatory changes.'
repair
# Coalesce event bursts while keeping outstanding repairs scheduled independently.
next_check=$((SECONDS + 5))
next_health=$((SECONDS + health_interval))
event_pending=0
while true; do
  check_at=$retry_at
  if (( event_pending && (check_at == 0 || next_check < check_at) )); then
    check_at=$next_check
  fi
  periodic=0
  if (( next_health <= SECONDS )); then
    periodic=1
    next_health=$((SECONDS + health_interval))
  fi
  if (( periodic || (check_at != 0 && check_at <= SECONDS) )); then
    repair "$periodic"
    next_check=$((SECONDS + 5))
    event_pending=0
  fi
  wake_at=$next_health
  if (( retry_at != 0 && retry_at < wake_at )); then wake_at=$retry_at; fi
  if (( event_pending && next_check < wake_at )); then wake_at=$next_check; fi
  remaining=$((wake_at - SECONDS))
  if (( remaining <= 0 )); then continue; fi
  if IFS= read -r -t "$remaining" _ <&7; then
    event_pending=1
  elif (( $? > 128 || SECONDS >= wake_at )); then
    continue # A scheduled check is due.
  else
    break
  fi
done
log ERROR 'Regulatory event stream closed unexpectedly.'
exit 1
