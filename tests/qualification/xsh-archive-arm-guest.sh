#!/bin/sh
set -eu
mkdir -p /qual/state /qual/data /qual/run /qual/tools
export HOME=/qual CTRS_STATE_DIR=/qual/state CTRS_DATA_DIR=/qual/data CTRS_SOCKET=/qual/run/docker.sock
for tool in bzip2 xz zstd; do
  printf "#!/bin/sh\necho invoked > /qual/%s-invoked\nexit 1\n" "$tool" > "/qual/tools/$tool"
  chmod +x "/qual/tools/$tool"
done
# shellcheck disable=SC2123
PATH=/qual/tools
export PATH
/qual-bin/ctrs daemon > /qual/daemon.log 2>&1 &
pid=$!
cleanup() { kill -TERM "$pid" 2>/dev/null || :; wait "$pid" || :; }
interrupted() { trap - EXIT HUP INT TERM; cleanup; kill -s "$1" "$$"; }
trap cleanup EXIT
trap "interrupted HUP" HUP
trap "interrupted INT" INT
trap "interrupted TERM" TERM
ready=0
attempt=0
while [ "$attempt" -lt 10 ]; do
  attempt=$((attempt + 1))
  if /qual-bin/ctrs client -H unix:///qual/run/docker.sock version >/dev/null 2>&1; then ready=1; break; fi
  /bin/sleep 1
done
if [ "$ready" != 1 ]; then /bin/cat /qual/daemon.log; exit 1; fi
for format in bz2 xz zst; do
  /qual-bin/ctrs client -H unix:///qual/run/docker.sock import - "archive-$format:latest" < "/qual-fixtures/copy.tar.$format"
done
/qual-bin/ctrs client -H unix:///qual/run/docker.sock import - copy-root:latest < /qual-rootfs.tar
id=$(/qual-bin/ctrs client -H unix:///qual/run/docker.sock run -d --network none copy-root:latest /bin/busybox sleep 300)
for format in bz2 xz zst; do
  code=$(/usr/bin/curl --silent --show-error --unix-socket /qual/run/docker.sock --output /qual/response --write-out "%{http_code}" --request PUT --data-binary @"/qual-fixtures/copy.tar.$format" "http://localhost/v1.47/containers/$id/archive?path=/")
  test "$code" = 200 || { /bin/cat /qual/response; exit 1; }
  got=$(/qual-bin/ctrs client -H unix:///qual/run/docker.sock exec "$id" /bin/busybox cat /x/f)
  test "$got" = "hello c7"
  hash=$(/qual-bin/ctrs client -H unix:///qual/run/docker.sock exec "$id" /bin/busybox sha256sum /x/f)
  case "$hash" in 7d7e52c2c718259b809eadae4b925c2f6b9a6df88152dd843f48c6dcfbdfcad8*) ;; *) exit 1 ;; esac
  printf "COPY_OK %s sha256=%s\n" "$format" "$hash"
  size=$(/usr/bin/wc -c < "/qual-fixtures/copy.tar.$format")
  /bin/dd if="/qual-fixtures/copy.tar.$format" of=/qual/half bs=1 count=$((size / 2)) 2>/dev/null
  code=$(/usr/bin/curl --silent --show-error --unix-socket /qual/run/docker.sock --output /qual/response --write-out "%{http_code}" --request PUT --data-binary @/qual/half "http://localhost/v1.47/containers/$id/archive?path=/")
  test "$code" = 500 || { /bin/cat /qual/response; exit 1; }
  printf "TRUNCATED_REJECTED %s\n" "$format"
done
set +e
/usr/bin/curl --silent --unix-socket /qual/run/docker.sock --max-time 2 --output /qual/response --request PUT --header "Content-Length: 1048576" --data-binary @/qual/half "http://localhost/v1.47/containers/$id/archive?path=/"
disconnect_status=$?
set -e
printf "DISCONNECT_CURL_STATUS %s\n" "$disconnect_status"
test "$disconnect_status" -eq 28
/qual-bin/ctrs client -H unix:///qual/run/docker.sock version >/dev/null
/qual-bin/ctrs client -H unix:///qual/run/docker.sock exec "$id" /bin/busybox cat /x/f >/dev/null
printf "DISCONNECT_RECOVERED\n"
/qual-bin/ctrs client -H unix:///qual/run/docker.sock rm -f "$id" >/dev/null
for tool in bzip2 xz zstd; do test ! -e "/qual/$tool-invoked"; done
printf "NO_CODEC_STUB_EXEC\n"
