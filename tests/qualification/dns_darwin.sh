#!/bin/sh
set -eu

: "${BIN:?set BIN to the signed candidate ctrs executable}"
: "${GUEST_DIR:?set GUEST_DIR to candidate guest assets}"
: "${ROOTFS:?set ROOTFS to an ARM BusyBox root filesystem tar}"
: "${WORK:?set WORK to a new private scratch directory}"
if [ -e "$WORK" ]; then printf '%s\n' 'WORK already exists' >&2; exit 2; fi
mkdir -p "$WORK/data/vm" "$WORK/state"
cp -c "$GUEST_DIR/data.img" "$WORK/data/vm/data.img"
socket="$WORK/docker.sock"
export CTRS_DATA_DIR="$WORK/data" CTRS_STATE_DIR="$WORK/state" CTRS_SOCKET="$socket" CTRS_GUEST_DIR="$GUEST_DIR"
export CTRS_CPUS=1 CTRS_MEMORY_MIB=1024 CTRS_TEST_NO_NAT_LEGS=1
"$BIN" daemon > "$WORK/daemon.log" 2>&1 &
pid=$!
cleanup() { kill -TERM "$pid" 2>/dev/null || :; wait "$pid" || :; }
interrupted() { trap - EXIT HUP INT TERM QUIT; cleanup; kill -s "$1" "$$"; }
trap cleanup EXIT
trap 'interrupted HUP' HUP
trap 'interrupted INT' INT
trap 'interrupted TERM' TERM
trap 'interrupted QUIT' QUIT

ready=0
attempt=0
while [ "$attempt" -lt 30 ]; do
    attempt=$((attempt + 1))
    if "$BIN" client -H "unix://$socket" version >/dev/null 2>&1; then ready=1; break; fi
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    sleep 1
done
if [ "$ready" != 1 ]; then cat "$WORK/daemon.log"; exit 1; fi

"$BIN" client -H "unix://$socket" import - dns-root:latest < "$ROOTFS"
"$BIN" client -H "unix://$socket" network create --subnet 172.30.23.0/24 fnd7-dns >/dev/null
id=$("$BIN" client -H "unix://$socket" run -d --name dns-target --network fnd7-dns --ip 172.30.23.20 --network-alias dns-alias dns-root:latest /bin/busybox sleep 300)
for name in dns-target dns-alias; do
    result=$("$BIN" client -H "unix://$socket" run --rm --network fnd7-dns --dns 127.0.0.1 dns-root:latest /bin/busybox nslookup "$name")
    printf '%s\n' "$result"
    printf '%s\n' "$result" | grep -q "Name:.*$name"
    printf '%s\n' "$result" | grep -q 'Address:.*172\.30\.23\.20[[:space:]]*$'
done
resolver=$("$BIN" client -H "unix://$socket" run -d --name dns-override --network fnd7-dns --ip 172.30.23.53 dns-root:latest /bin/busybox sh -c '/bin/busybox nc -v -u -l -s 172.30.23.53 -p 53 > /query; /bin/busybox sleep 60')
"$BIN" client -H "unix://$socket" run --rm --network fnd7-dns --dns 172.30.23.53 dns-root:latest /bin/busybox sh -c '/bin/busybox timeout 3 /bin/busybox nslookup override.test || :'
bytes=$("$BIN" client -H "unix://$socket" exec "$resolver" /bin/busybox sh -c '/bin/busybox wc -c < /query')
printf 'DNS_OVERRIDE_CAPTURE %s bytes\n' "$bytes"
"$BIN" client -H "unix://$socket" logs "$resolver"
test "$bytes" -gt 12
labels=$("$BIN" client -H "unix://$socket" exec "$resolver" /bin/busybox strings /query)
printf '%s\n' "$labels" | grep -q '^override$'
printf 'DNS_OVERRIDE_RECEIVED %s bytes\n' "$bytes"
"$BIN" client -H "unix://$socket" rm -f "$resolver" >/dev/null
"$BIN" client -H "unix://$socket" rm -f "$id" >/dev/null
"$BIN" client -H "unix://$socket" network rm fnd7-dns >/dev/null
printf 'DNS_NAMES_AND_ALIAS_OK\n'
