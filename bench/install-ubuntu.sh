#!/bin/bash
# Installs the benchmark tools and the competitor engines on Ubuntu 24.04 (run as root).
# The everyday (non-root) user who runs Colima and Lima: run with sudo, or set BENCH_USER.
BENCH_USER=${BENCH_USER:-${SUDO_USER:?run with sudo or set BENCH_USER}}
set -eu
export DEBIAN_FRONTEND=noninteractive
echo "### apt"
apt-get -qq update
apt-get -qq install -y hyperfine fio iperf3 podman crun qemu-system-x86 qemu-utils curl jq >/dev/null
# The tools' versions, URLs, sizes and SHA-256 digests are pinned in sources.lock.json.
lock=$(cd "$(dirname "$0")/.." && pwd)/sources.lock.json
# fetch_verified NAME FILE: fetch the lock's input NAME to FILE unless FILE already matches its pin.
fetch_verified() {
  name=$1 file=$2
  url=$(jq -er --arg n "$name" '.inputs[] | select(.name == $n) | .url' "$lock")
  sum=$(jq -er --arg n "$name" '.inputs[] | select(.name == $n) | .sha256' "$lock")
  size=$(jq -er --arg n "$name" '.inputs[] | select(.name == $n) | .size' "$lock")
  if [ -f "$file" ] && [ "$(wc -c < "$file")" = "$size" ] && echo "$sum  $file" | sha256sum -c - >/dev/null 2>&1; then return; fi
  rm -f "$file"
  curl -fsSL --retry 3 -o "$file.part" "$url"
  { [ "$(wc -c < "$file.part")" = "$size" ] && echo "$sum  $file.part" | sha256sum -c - >/dev/null; } || { rm -f "$file.part"; echo "$file: size or SHA-256 mismatch against sources.lock.json" >&2; exit 1; }
  mv "$file.part" "$file"
}

echo "### docker engine (static tarball, no apt, no service)"
mkdir -p /opt/docker-ce && cd /opt/docker-ce
fetch_verified docker-static docker-29.9.2.tgz
tar xzf docker-29.9.2.tgz --strip-components=1
./dockerd --version
echo "### nerdctl-full (containerd, runc, cni)"
mkdir -p /opt/nerdctl && cd /opt/nerdctl
fetch_verified nerdctl-full nerdctl-full-2.4.1-linux-amd64.tar.gz
tar xzf nerdctl-full-2.4.1-linux-amd64.tar.gz
./bin/nerdctl --version; ./bin/containerd --version
echo "### lima + colima"
mkdir -p /opt/lima && cd /opt/lima
fetch_verified lima lima-2.2.1-Linux-x86_64.tar.gz
tar xzf lima-2.2.1-Linux-x86_64.tar.gz
fetch_verified colima /usr/local/bin/colima
chmod +x /usr/local/bin/colima
ln -sf /opt/lima/bin/limactl /usr/local/bin/limactl
/usr/local/bin/colima version | head -1; limactl --version
usermod -aG kvm "$BENCH_USER"
echo "### versions"
hyperfine --version; fio --version; iperf3 --version | head -1; podman --version; crun --version | head -1; qemu-system-x86_64 --version | head -1
echo "### done"
