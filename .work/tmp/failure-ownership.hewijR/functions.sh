engine_starts=()
engine_start_identity() {
  local parent state started
  read -r parent state started < <(ps -p "$1" -o ppid=,state=,lstart=) || return 1
  [ "$parent" = "$$" ] && [[ "$state" != Z* ]] && [ -n "$started" ] || return 1
  printf '%s\n' "$started"
}
signal_engine() {
  local signal=$1 pid=$2 started
  started=$(engine_start_identity "$pid") || return 1
  [ "$started" = "${engine_starts[$pid]:-}" ] && kill "$signal" "$pid"
}
