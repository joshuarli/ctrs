#!/bin/sh
# Huge pages, hugetlbfs and NUMA placement (CTRS-17, CTRS-18): builds
# tests/guest-memory.c and checks the guest against what it was booted with.
# Runs inside an Alpine container with CAP_SYS_NICE, which mbind and
# move_pages need under the default seccomp profile, as on Docker. Prints
# "<name> ok: ..." or "<name> FAIL: ..." for each check and exits 1 on a
# failure. Any engine can run it:
#
#   docker run --rm --cap-add SYS_NICE -v "$PWD/tests:/t:ro" [-v VOLUME:/hugetlbfs] alpine:3.22 \
#     sh /t/guest-memory.sh [PAGESIZE [NODES [POOLS]]]
#
# PAGESIZE is the expected base page size (default 4096), NODES the expected
# NUMA node count (default 1) and POOLS the huge page pools that must have
# free pages ("2M", "1G" or "2M 1G"; default none, when MAP_HUGETLB must fail
# with ENOMEM). With two or more nodes, base pages and each pool's pages are
# bound to node 1. A hugetlbfs volume mounted at /hugetlbfs is checked too:
#
#   docker volume create --opt type=hugetlbfs --opt device=nodev --opt o=pagesize=2M VOLUME
pagesize=${1:-4096}
nodes=${2:-1}
pools=${3:-}
timeout 120 apk add -q gcc musl-dev >/dev/null 2>&1 || { echo "setup FAIL: apk add"; exit 1; }
work=$(mktemp -d "${TMPDIR:-/tmp}/memory.XXXXXX") || exit 1
probe=$work/probe
gcc -O1 -o "$probe" /t/guest-memory.c || { echo "setup FAIL: build"; exit 1; }
failed=0
say() { case "$1" in *" ok"*) echo "$1" ;; *) echo "$1"; failed=1 ;; esac; }
run() { line=$("$@") || failed=1; echo "$line"; }

got=$(getconf PAGESIZE)
if [ "$got" = "$pagesize" ]; then say "pagesize ok: $got"; else say "pagesize FAIL: $got, want $pagesize"; fi
count=0
for n in /sys/devices/system/node/node[0-9]*; do [ -d "$n" ] && count=$((count + 1)); done
if [ "$count" = "$nodes" ]; then say "nodes ok: $count ($(cat /sys/devices/system/node/online))"; else say "nodes FAIL: $count, want $nodes"; fi

for pool in 2M 1G; do
  case $pool in 2M) mib=2 kib=2048 ;; 1G) mib=1024 kib=1048576 ;; esac
  free=$(cat "/sys/kernel/mm/hugepages/hugepages-${kib}kB/free_hugepages" 2>/dev/null || echo none)
  case " $pools " in
    *" $pool "*)
      if [ "$free" = none ] || [ "$free" -lt 1 ]; then say "hugetlb-$pool FAIL: $free free pages"; continue; fi
      run "$probe" hugetlb "$mib"
      if [ "$nodes" -ge 2 ]; then
        node1=$(cat "/sys/devices/system/node/node1/hugepages/hugepages-${kib}kB/free_hugepages")
        echo "hugetlb-$pool pool: $free free, $node1 on node 1"
        run "$probe" hugetlb "$mib" 1
      fi
      ;;
    *)
      out=$("$probe" hugetlb "$mib")
      case $out in
        *"(errno 12)"*) say "hugetlb-$pool-unreserved ok: MAP_HUGETLB fails with ENOMEM ($free free)" ;;
        *) say "hugetlb-$pool-unreserved FAIL: $out" ;;
      esac
      ;;
  esac
done

if [ "$nodes" -ge 2 ]; then
  run "$probe" anon 1
fi

mount=$(grep ' /hugetlbfs hugetlbfs ' /proc/mounts)
if [ -n "$mount" ]; then
  case $mount in
    *pagesize=1024M*) mib=1024 ;;
    *pagesize=32M*) mib=32 ;;
    *) mib=2 ;;
  esac
  check=$(printf '%s\n' "$mount" | cut -d' ' -f1-4)
  echo "hugetlbfs mount: $check"
  free=$(cat "/sys/kernel/mm/hugepages/hugepages-$((mib * 1024))kB/free_hugepages" 2>/dev/null || echo 0)
  if [ "$free" -lt 1 ]; then
    say "hugetlbfs FAIL: no free ${mib} MiB pages for this mount; give the volume o=pagesize=2M or o=pagesize=1G to match a pool"
  elif [ "$nodes" -ge 2 ]; then
    run "$probe" hugetlbfs /hugetlbfs/probe "$mib" 1
  else
    run "$probe" hugetlbfs /hugetlbfs/probe "$mib"
  fi
  rm -f /hugetlbfs/probe
fi
exit "$failed"
