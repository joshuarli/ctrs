# Guest kernel features for crabc: huge pages, NUMA, 16 KiB pages (2026-11-28)

CTRS-17 to CTRS-19 were filed for crabc (`~/d/crabc`). Its mimalloc port must
qualify `MAP_HUGETLB` and hugetlbfs, NUMA placement with `mbind` and 16 KiB
base pages natively on arm64 Linux. The OrbStack guests
it used have none of these. The user-facing options are in
[development.md](../development.md#guest-kernel-options), and the decisions
in [decisions.md](../decisions.md).

Host: 18-core Apple silicon Mac with 48 GiB of memory, busy (load 13 to 15
throughout). Guest: Linux 6.18.58, the daemon default of 17 vCPUs and 8 GiB.
The engine was a private daemon with its own `CTRS_DATA_DIR`,
`CTRS_STATE_DIR` and `CTRS_SOCKET` under `.work/tmp/lane`. Kernels were built
with `cargo xtask kernel` and `cargo xtask kernel --page-size 16k`.

## Default kernel cost

The default kernel gained `CONFIG_HUGETLBFS` and `CONFIG_NUMA` with
`CONFIG_NUMA_EMU`. It was compared with the kernel built from `4e1de56`, the
same host binary booting each from its own guest directory, in two
interleaved rounds of five cold boots (`CTRS_IDLE_SECS=1`, so every run
woke a sleeping VM).

| | baseline | with hugetlb and NUMA |
| --- | --- | --- |
| `Image` bytes | 18,802,696 | 19,062,792 (+260,096) |
| `VM booted` ms, round 1 | 279 254 286 254 288 | 213 265 335 228 234 |
| `VM booted` ms, round 2 | 244 277 250 164 224 | 196 181 182 268 203 |
| `MemTotal` | 8,209,996 kB | 8,209,732 kB (−264 kB) |
| idle `MemAvailable`, ten boots | 8,010,844 to 8,016,036 kB | 8,008,452 to 8,013,120 kB |

The 264 KiB is the larger kernel image. One further pair of boots showed
`MemFree` 18 MiB higher and `Slab` 604 KiB lower on the new kernel, the
opposite sign of the medians, so the idle differences are noise. Boot
latency is unchanged within that noise. With no options set, the command line
is byte-identical, no pool is reserved and there is one node,
`/sys/devices/system/node/node0`. `MAP_HUGETLB` now fails with `ENOMEM`
instead of `ENOSYS`, and `mbind` works on that node instead of returning
`ENOSYS`.

## CTRS-17: huge pages and hugetlbfs

```sh
CTRS_HUGEPAGES_2M=512 CTRS_HUGEPAGES_1G=2 CTRS_NUMA_NODES=2 target/release/ctrs daemon &
docker volume create --opt type=hugetlbfs --opt device=nodev --opt o=pagesize=2M hugetlbfs-2m
docker volume create --opt type=hugetlbfs --opt device=nodev --opt o=pagesize=1G hugetlbfs-1g
docker run --rm --cap-add SYS_NICE -v "$PWD/tests:/t:ro" -v hugetlbfs-1g:/hugetlbfs alpine:3.22 \
  sh /t/guest-memory.sh 4096 2 "2M 1G"          # exit 0, both volumes
```

```text
hugetlb ok: MAP_HUGETLB|MAP_HUGE_2MB, KernelPageSize 2048 kB
hugetlb ok: MAP_HUGETLB|MAP_HUGE_1GB, KernelPageSize 1048576 kB
hugetlbfs mount: nodev /hugetlbfs hugetlbfs rw,relatime,pagesize=1024M
hugetlbfs ok: MAP_SHARED /hugetlbfs/probe (1024 MiB), KernelPageSize 1048576 kB; move_pages: 1/1 on node 1; ...
```

With no pool, `tests/guest-memory.sh 4096 1` exits 0 with
`hugetlb-2M-unreserved ok: MAP_HUGETLB fails with ENOMEM (0 free)`, and the
same line for 1G. `HugePages_Free` and the per-size `free_hugepages` match
the request, 512 and 2.

Linux counts both pools in `MemTotal` and leaves them out of
`MemAvailable`, so the agent's balloon measure
(`MemTotal − MemAvailable − balloon`) already holds them. With
`CTRS_BALLOON_QUIET_SECS=1` and 3 GiB reserved, `CtrsMemoryUsed` read
3,323 MiB. The target shrank in 768 MiB steps from 7,424 to 3,767 MiB and
held there. The guest kept 272,824 kB `MemAvailable` beside 3,145,728 kB
`Hugetlb`, and 1 GiB and 2 MiB mappings still succeeded afterwards. No
balloon change was needed. An oversized pool is refused before boot:

```text
docker: Error response from daemon: CTRS_HUGEPAGES_2M=0 and CTRS_HUGEPAGES_1G=8 reserve 8192 MiB of the VM's 8192 MiB: leave at least 1024 MiB unreserved (reserve fewer, or raise CTRS_MEMORY_MIB).
```

## CTRS-18: NUMA nodes and mbind

6.18.58 supports NUMA emulation on arm64: `CONFIG_NUMA_EMU` depends on
`X86 || GENERIC_ARCH_NUMA` (`mm/Kconfig`), arm64 `NUMA` selects
`GENERIC_ARCH_NUMA`, and `drivers/base/arch_numa.c` parses `numa=fake=`. The
same run as above printed:

```text
nodes ok: 2 (0-1)
hugetlb-2M pool: 512 free, 256 on node 1
hugetlb ok: MAP_HUGETLB|MAP_HUGE_2MB, KernelPageSize 2048 kB; move_pages: 1/1 on node 1; numa_maps: ffff96e00000 bind:1 file=/anon_hugepage\040(deleted) huge anon=1 dirty=1 N1=1 kernelpagesize_kB=2048
hugetlb-1G pool: 2 free, 1 on node 1
hugetlb ok: MAP_HUGETLB|MAP_HUGE_1GB, KernelPageSize 1048576 kB; move_pages: 1/1 on node 1; numa_maps: ffff40000000 bind:1 file=/anon_hugepage\040(deleted) huge anon=1 dirty=1 N1=1 kernelpagesize_kB=1048576
anon ok: 64 base pages, KernelPageSize 4 kB; move_pages: 64/64 on node 1; numa_maps: ffff952ce000 bind:1 anon=64 dirty=64 active=2 N1=64 kernelpagesize_kB=4
```

`numactl --hardware` reports `available: 2 nodes (0-1)`, 4,013 and 4,015 MB,
every CPU in both nodes' lists, and distance 10 between them. Each node
holds 4 GiB plus half of each boot pool, which is what crabc's
`allocator-huge-numa-qualification` asks for: two online nodes, each with a
free 1 GiB page. Placement was checked both with `move_pages(2)` and with
`/proc/self/numa_maps`. Under the default seccomp profile `mbind` and
`move_pages` need `CAP_SYS_NICE`, as on Docker.

## CTRS-19: 16 KiB base pages

`CTRS_PAGE_SIZE=16k` boots `guest/out/Image-16k` (19,480,584 bytes) in 251 ms
with the unchanged `ctrs-init`. Results on it:

- `getconf PAGESIZE` prints 16384 in `alpine:3.22`. `apk add` and HTTPS work.
- `tests/guest-memory.sh 16384 2 "2M 1G"` passes with a 2 MiB hugetlbfs
  volume (2 MiB is the contiguous-PTE size and 1 GiB the contiguous-PMD size
  on 16 KiB pages). The base pages show `KernelPageSize 16 kB`. A hugetlbfs
  volume without `pagesize=` defaults to 32 MiB, which has no pool, and
  fails with `ENOMEM`.
- `debian:trixie`, `ubuntu:24.04`, `python:3.13-alpine` (`mmap.PAGESIZE`
  16384) and `node:22-alpine` (v22.23.5) run. So does `redis:7`
  (`mem_allocator:jemalloc-5.3.0`; SET and GET work).
- jemalloc built for 64 KiB pages works: Alpine's `jemalloc`, Debian's
  `libjemalloc2` 5.3.0-3 and Ubuntu's 5.3.0-2build1 under `LD_PRELOAD`.
  jemalloc 5.3.0 built `--with-lg-page=12` prints `<jemalloc>: Unsupported
  system page size` and the process segfaults (exit 139). Configured on the
  guest, it detects `LG_PAGE 14` and works.
- amd64 images do not run: `rosetta error: unable to mmap ELF: 22`.
- `min_free_kbytes` is 414,256 against 45,056 on the 4 KiB kernel, because
  khugepaged raises it for 32 MiB pageblocks (capped at 5% of memory). Idle
  `MemAvailable` is 7,501,344 kB against about 8,010,000. `MemTotal` is
  8,319,952 kB because the page array is smaller.
- `tests/e2e.sh` against this engine: 489 passed, 20 failed, in 133 s. Four
  failures are Rosetta (`rosetta-uname`, `rosetta-binary`,
  `rosetta-amd64-only-repo`, `rosetta-node`). The other 16 are harness
  failures on this Mac: the `pty`, `scratch_dir` and `scratch_remove`
  helpers are not visible to the commands the suite runs, and the registry
  checks fail in `env` on a `PATH` entry containing a space
  (`Custom.app/Contents/MacOS`).

