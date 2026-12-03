#!/bin/sh
set -eu
: "${BIN:?set BIN to the signed candidate Darwin executable}"
: "${FIXTURES:?set FIXTURES to archive-codecs fixtures}"
: "${ROOTFS:?set ROOTFS to an ARM BusyBox root filesystem tar}"
: "${GUEST_DIR:?set GUEST_DIR to the installed guest assets}"
: "${WORK:?set WORK to a new private scratch directory}"
if [ -e "$WORK" ]; then echo "WORK already exists" >&2; exit 2; fi
mkdir -p "$WORK/data/vm" "$WORK/state" "$WORK/tools" "$WORK/out"
cp -c "$GUEST_DIR/data.img" "$WORK/data/vm/data.img"
for tool in bzip2 xz zstd; do
  printf '#!/bin/sh\necho invoked > "%s/%s-invoked"\nexit 1\n' "$WORK" "$tool" > "$WORK/tools/$tool"
  chmod +x "$WORK/tools/$tool"
done
socket="$WORK/docker.sock"
export CTRS_DATA_DIR="$WORK/data" CTRS_STATE_DIR="$WORK/state" CTRS_SOCKET="$socket" CTRS_GUEST_DIR="$GUEST_DIR"
export CTRS_CPUS=1 CTRS_MEMORY_MIB=1024 CTRS_TEST_NO_NAT_LEGS=1
PATH="$WORK/tools" "$BIN" daemon > "$WORK/daemon.log" 2>&1 &
pid=$!
cleanup() { kill -TERM "$pid" 2>/dev/null || :; wait "$pid" || :; }
interrupted() { trap - EXIT HUP INT TERM; cleanup; kill -s "$1" "$$"; }
trap cleanup EXIT
trap 'interrupted HUP' HUP
trap 'interrupted INT' INT
trap 'interrupted TERM' TERM
ready=0
attempt=0
while [ "$attempt" -lt 30 ]; do
  attempt=$((attempt + 1))
  if "$BIN" client -H "unix://$socket" version >/dev/null 2>&1; then ready=1; break; fi
  if ! kill -0 "$pid" 2>/dev/null; then break; fi
  sleep 1
done
if [ "$ready" != 1 ]; then cat "$WORK/daemon.log"; exit 1; fi
for format in bz2 xz zst; do
  "$BIN" client -H "unix://$socket" import - "archive-$format:latest" < "$FIXTURES/copy.tar.$format"
done
"$BIN" client -H "unix://$socket" import - copy-root:latest < "$ROOTFS"
id=$("$BIN" client -H "unix://$socket" run -d --network none copy-root:latest /bin/busybox sleep 300)
for format in bz2 xz zst; do
  code=$(/usr/bin/curl --silent --show-error --unix-socket "$socket" --output "$WORK/response" --write-out "%{http_code}" --request PUT --data-binary @"$FIXTURES/copy.tar.$format" "http://localhost/v1.47/containers/$id/archive?path=/")
  test "$code" = 200 || { cat "$WORK/response"; exit 1; }
  "$BIN" client -H "unix://$socket" cp "$id:/x" "$WORK/out/$format"
  hash=$(/usr/bin/shasum -a 256 "$WORK/out/$format/f")
  case "$hash" in 7d7e52c2c718259b809eadae4b925c2f6b9a6df88152dd843f48c6dcfbdfcad8*) ;; *) exit 1 ;; esac
  printf 'COPY_OK %s %s\n' "$format" "$hash"
  size=$(wc -c < "$FIXTURES/copy.tar.$format")
  dd if="$FIXTURES/copy.tar.$format" of="$WORK/half" bs=1 count=$((size / 2)) 2>/dev/null
  code=$(/usr/bin/curl --silent --show-error --unix-socket "$socket" --output "$WORK/response" --write-out "%{http_code}" --request PUT --data-binary @"$WORK/half" "http://localhost/v1.47/containers/$id/archive?path=/")
  test "$code" = 500 || { cat "$WORK/response"; exit 1; }
  printf 'TRUNCATED_REJECTED %s\n' "$format"
done
set +e
/usr/bin/curl --silent --unix-socket "$socket" --max-time 2 --output "$WORK/response" --request PUT --header "Content-Length: 1048576" --data-binary @"$WORK/half" "http://localhost/v1.47/containers/$id/archive?path=/"
disconnect_status=$?
set -e
printf 'DISCONNECT_CURL_STATUS %s\n' "$disconnect_status"
test "$disconnect_status" -eq 28
"$BIN" client -H "unix://$socket" version >/dev/null
"$BIN" client -H "unix://$socket" exec "$id" /bin/busybox cat /x/f >/dev/null
printf 'DISCONNECT_RECOVERED\n'
"$BIN" client -H "unix://$socket" rm -f "$id" >/dev/null
for tool in bzip2 xz zstd; do test ! -e "$WORK/$tool-invoked"; done
printf 'NO_CODEC_STUB_EXEC\n'
