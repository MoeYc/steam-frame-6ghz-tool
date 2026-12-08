#!/usr/bin/env bash
# Managed by Steam Frame 6 GHz Tool. Do not edit in place.
set -euo pipefail
export PATH=/usr/bin:/bin
umask 077

state_file=$(dirname -- "$0")/regdom-watch.attempts

reg_state() {
  local state
  state=$(iw reg get) || return 1
  awk '
    /^global$/ { section = "global" }
    /^phy#/ { section = ($0 ~ /^phy#0([[:space:]]|$)/ ? "phy0" : "other") }
    /^[[:space:]]*country [A-Z0-9][A-Z0-9]:/ {
      if (section == "global") global = $2
      if (section == "phy0") phy0 = $2
    }
    END {
      if (!global || !phy0) exit 1
      print (global == "US:" && phy0 == "US:" ? "us" : "mismatch")
    }
  ' <<< "$state"
}

reserve_attempt() (
  local now stamp oldest_attempt=0 last_attempt=0 attempts=0 recent='' tmp="$state_file.tmp"
  exec 9>"$state_file.lock" || return 3
  flock -x 9 || return 3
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
retry_at=0
repair() {
  local state delay status
  if ! state=$(reg_state); then
    retry_at=$((SECONDS + 5))
    if (( read_warned == 0 )); then
      echo 'Could not read both regulatory regions; no write requested.' >&2
      read_warned=1
    fi
    return 0
  fi
  read_warned=0
  if [[ $state == us ]]; then
    retry_at=0
    warned=0
    return 0
  fi
  if delay=$(reserve_attempt); then
    warned=0
    retry_at=$((SECONDS + 5))
  else
    status=$?
    if (( status == 1 || status == 2 )); then
      retry_at=$((SECONDS + delay))
      if (( status == 2 && warned == 0 )); then
        echo 'Region is not US; waiting after three attempts in one hour.' >&2
        warned=1
      fi
    else
      retry_at=0
      echo 'Could not reserve a regulatory write attempt; no write requested.' >&2
    fi
    return 0
  fi
  echo 'Regulatory state changed; requesting US.'
  if ! iw reg set US; then
    echo 'Could not request US regulatory state.' >&2
    return 0
  fi
  sleep 1
  case $(reg_state) in
    us) retry_at=0 ;;
    mismatch) echo 'US was requested but global and phy#0 are not both US.' >&2 ;;
    *) echo 'US was requested but the regulatory regions could not be read back.' >&2 ;;
  esac
}

# A cold-plugged phy can appear after systemd starts this service.
for ((i = 0; i < 30; i++)); do
  if iw phy phy0 info >/dev/null 2>&1; then break; fi
  sleep 1
done
# Open the event stream before the initial check to avoid missing startup changes.
if stdbuf -oL iw event -T | {
  repair
  echo 'Monitoring regulatory changes.'
  # Coalesce event bursts while keeping outstanding repairs scheduled independently.
  next_check=$((SECONDS + 5))
  event_pending=0
  while true; do
    check_at=$retry_at
    if (( event_pending && (check_at == 0 || next_check < check_at) )); then
      check_at=$next_check
    fi
    if (( check_at != 0 )); then
      remaining=$((check_at - SECONDS))
      if (( remaining <= 0 )); then
        repair
        next_check=$((SECONDS + 5))
        event_pending=0
        continue
      fi
      if IFS= read -r -t "$remaining" _; then
        event_pending=1
      elif (( $? > 128 || SECONDS >= check_at )); then
        continue # A scheduled check is due.
      else
        break # The event stream closed.
      fi
    elif IFS= read -r _; then
      event_pending=1
    else
      break
    fi
  done
}; then
  echo 'Regulatory event stream closed unexpectedly.' >&2
else
  echo "Regulatory event stream failed (exit $?)." >&2
fi
exit 1
