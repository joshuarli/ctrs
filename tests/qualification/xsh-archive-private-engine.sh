#!/bin/sh
set -eu
: "${BIN:?set BIN to the directory containing ctrs and ctrs-init}"
: "${FIXTURES:?set FIXTURES to archive-codecs fixtures}"
: "${IMAGE:?set IMAGE to the cached toolchain image digest}"
: "${MODE:?set MODE to baseline or candidate}"
: "${ROOTFS:?set ROOTFS to a root filesystem tar}"
case "$MODE" in baseline|candidate) ;; *) exit 2 ;; esac
exec /usr/local/bin/docker -H unix:///run/ctrs/docker.sock run --rm --pull=never --network none --privileged --cpus 2 --memory 4g --tmpfs /var/lib/ctrs:size=1g --tmpfs /qual:size=512m \
  -v /usr:/usr:ro -v /bin:/bin:ro -v /lib:/lib:ro -v "$BIN:/qual-bin:ro" -v "$FIXTURES:/qual-fixtures:ro" -v "$ROOTFS:/qual-rootfs.tar:ro" -e "MODE=$MODE" "$IMAGE" /bin/sh -c '
set -eu
mkdir -p /qual/state /qual/data /qual/run /qual/tools
export HOME=/qual CTRS_STATE_DIR=/qual/state CTRS_DATA_DIR=/qual/data CTRS_SOCKET=/qual/run/docker.sock
if [ "$MODE" = candidate ]; then
  for tool in bzip2 xz zstd; do
    printf "#!/bin/sh\necho invoked > /qual/%s-invoked\nexit 1\n" "$tool" > "/qual/tools/$tool"
    chmod +x "/qual/tools/$tool"
  done
  PATH=/qual/tools
else
  PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
  for tool in bzip2 xz zstd; do command -v "$tool" >/dev/null; done
fi
export PATH
/usr/bin/strace -ff -e trace=process -o /qual/trace /qual-bin/ctrs daemon > /qual/daemon.log 2>&1 &
pid=$!
cleanup() { daemon=$(/usr/bin/pgrep -P "$pid" -x ctrs || :); if [ -n "$daemon" ]; then kill -TERM "$daemon" 2>/dev/null || :; fi; wait "$pid" || :; }
interrupted() { trap - EXIT HUP INT TERM; cleanup; kill -s "$1" "$$"; }
trap cleanup EXIT
trap "interrupted HUP" HUP
trap "interrupted INT" INT
trap "interrupted TERM" TERM
ready=0
for attempt in 1 2 3 4 5 6 7 8 9 10; do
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
  /usr/bin/python3 - "$id" "/qual-fixtures/copy.tar.$format" <<"PYTHON"
import socket, sys
body = open(sys.argv[2], "rb").read()
s = socket.socket(socket.AF_UNIX)
s.connect("/qual/run/docker.sock")
s.sendall((f"PUT /v1.47/containers/{sys.argv[1]}/archive?path=/ HTTP/1.1\r\nHost: localhost\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n").encode() + body)
result = b""
while chunk := s.recv(65536): result += chunk
if not result.startswith(b"HTTP/1.1 200 "): raise SystemExit(result.decode(errors="replace"))
PYTHON
  got=$(/qual-bin/ctrs client -H unix:///qual/run/docker.sock exec "$id" /bin/busybox cat /x/f)
  test "$got" = "hello c7"
  printf "COPY_OK %s\n" "$format"
done
for format in bz2 xz; do
  /usr/bin/python3 - "$id" "/qual-fixtures/copy.tar.$format" "$format" <<"PYTHON"
import json, socket, sys
body = open(sys.argv[2], "rb").read()
body = body[:len(body)//2]
s = socket.socket(socket.AF_UNIX)
s.settimeout(10)
s.connect("/qual/run/docker.sock")
s.sendall((f"PUT /v1.47/containers/{sys.argv[1]}/archive?path=/ HTTP/1.1\r\nHost: localhost\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n").encode() + body)
result = b""
while chunk := s.recv(65536): result += chunk
headers, payload = result.split(b"\r\n\r\n", 1)
status = headers.split(b"\r\n", 1)[0].decode()
message = json.loads(payload)["message"]
expected = {"bz2": "unexpected EOF", "xz": "exit status 1: xz: (stdin): Unexpected end of input\n"}[sys.argv[3]]
if status != "HTTP/1.1 500 Internal Server Error" or message != expected: raise SystemExit(f"{status}: {message!r}")
print(f"DIAGNOSTIC_OK {sys.argv[3]} {status} {message!r}")
PYTHON
done
/usr/bin/python3 - "$id" /qual-fixtures/copy.tar.xz <<"PYTHON"
import socket, sys
body = open(sys.argv[2], "rb").read()
s = socket.socket(socket.AF_UNIX)
s.settimeout(10)
s.connect("/qual/run/docker.sock")
s.sendall((f"PUT /v1.47/containers/{sys.argv[1]}/archive?path=/ HTTP/1.1\r\nHost: localhost\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n").encode() + body[:len(body)//2])
s.shutdown(socket.SHUT_WR)
result = b""
while chunk := s.recv(65536): result += chunk
if not result.startswith(b"HTTP/1.1 500 "): raise SystemExit(result.decode(errors="replace"))
print("ABORTED_UPLOAD_REJECTED")
PYTHON
/qual-bin/ctrs client -H unix:///qual/run/docker.sock exec "$id" /bin/busybox cat /x/f >/dev/null
printf "CONTAINER_ALIVE_AFTER_ABORT\n"
/qual-bin/ctrs client -H unix:///qual/run/docker.sock rm -f "$id" >/dev/null
if [ "$MODE" = candidate ]; then
  for tool in bzip2 xz zstd; do test ! -e "/qual/$tool-invoked"; done
  if /usr/bin/rg -n "execve\(\"[^\"]*/(bzip2|xz|zstd)\"" /qual/trace*; then exit 1; fi
  printf "NO_CODEC_EXEC\n"
fi
'
