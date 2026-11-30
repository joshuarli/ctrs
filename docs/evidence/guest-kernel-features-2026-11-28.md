# Guest kernel features for crabc: huge pages, NUMA, 16 KiB pages, SCHED_FIFO (2026-11-28)

CTRS-17 to CTRS-20 were filed for crabc (`~/d/crabc`). Its mimalloc port must
qualify `MAP_HUGETLB` and hugetlbfs, NUMA placement with `mbind`, 16 KiB base
pages and `SCHED_FIFO` progress natively on arm64 Linux. The OrbStack guests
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

## CTRS-20: SCHED_FIFO progress

`tests/sched-fifo-progress.sh` reproduces crabc's stall on the ctrs guest:

```sh
docker run --rm --cap-add SYS_NICE -v "$PWD/tests:/t:ro" alpine:3.22 sh /t/sched-fifo-progress.sh 6   # exit 1
```

```text
sched_rt_runtime_us 950000
pair trial 2 STALL: phase 1, progress 0, owner ops 334181677, no progress for 302 ms
  task 22 (fifo) R ... -21 0 2 ... 16 20 1 ...      (waiter: runnable, CPU 16, FIFO 20, never ran)
pair: 4 of 6 trials stalled; pair-sleep: 0 of 6; saturate: 6 of 6 ok, longest ordinary-thread gap 950-1247 ms
```

The stalls in `pair`:

- **Trigger.** A running SCHED_OTHER thread changes itself to SCHED_FIFO 10
  with `pthread_setschedparam` and spins without blocking. A SCHED_FIFO 20
  thread pinned to the same CPU then wakes from its own `nanosleep` timer and
  is never scheduled. That is crabc's `getset` setup.
- **Frequency.** 4 of 6, 4 of 8 and 4 of 8 trials in separate runs, on CPU 16
  and on CPU 5 alike. crabc saw 3 of 6 on OrbStack.
- **What a stall looks like.** The owner runs at full speed (1.3 to 1.6 G
  loop iterations and 500 ms of `se.sum_exec_runtime` per 0.5 s). The waiter
  stays runnable with `nr_switches` 1 and no runtime, until `RLIMIT_RTTIME`
  or `SIGKILL` ends the owner. A SCHED_OTHER task pinned to that CPU is not
  served by the fair deadline server either: one was runnable there for
  minutes with no runtime.
- **What ends it.** The CPU recovers once the switched thread blocks. With
  one 1 ms sleep after the policy change (`pair-sleep`), and when the owner
  turned FIFO before the waiter existed and then blocked waiting for it,
  0 trials of 6, 8 and 8 stalled. Once running, the waiter's 5,900
  preemptions per trial all happen, with gaps of at most 13 ms.

Ruled out:

- **RT throttling.** In 6.18.58 `sched_rt_runtime_exceeded()` is compiled only
  with `CONFIG_RT_GROUP_SCHED` (`kernel/sched/rt.c`). ctrs leaves that off, so
  `sched_rt_runtime_us` throttles nothing. CFS tasks get 50 ms a second from
  the fair deadline server instead: `saturate` (one FIFO spinner per vCPU)
  kept an ordinary thread progressing with gaps of 949 to 1,247 ms in 16 of
  16 trials.
- **`CONFIG_RT_GROUP_SCHED`.** It is off, so `SCHED_FIFO` is allowed in
  container cgroups and there is no per-group RT budget.
- **Timer migration.** `kernel.timer_migration=0` stalled 4 of 6 as well.
- **IPI delivery and vCPU preemption.** 12,000
  `membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED)` calls, each an IPI to a vCPU
  spinning in user space (SCHED_OTHER and SCHED_FIFO, CPUs 16 and 5),
  returned in 5 to 14 µs on average, 23 ms at worst, and never hung. During
  a stall the vCPU runs the owner at full speed, and the VM process used one
  host core.

The defect is in the guest kernel's scheduler (Linux 6.18.58): after a
running thread switches itself into SCHED_FIFO, its CPU stops preempting it
until it blocks. No ctrs setting or option causes this. Until the fix below,
a program avoids the stall by blocking once after it changes its own policy.
Both tested orderings did that.

### CTRS-20 follow-up (2026-11-30): which kernel, and the fix

Host: the same 18-core Apple silicon Mac, busy (load 8 to 20). Engines: one
private daemon at a time, each with its own `CTRS_DATA_DIR`, `CTRS_STATE_DIR`,
`CTRS_SOCKET` and `CTRS_GUEST_DIR` under `.work/`, 17 vCPUs. Each kernel was
built with `guest/kernel/build.sh` through `cargo xtask kernel`'s Docker
arguments in a per-version `ctrs-kbuild-<version>` volume, so no build touched
another version's tree or `/Users/josh/repos/ctrs/guest/out`. The guest printed
its own `uname -r` (`docker info --format '{{.KernelVersion}}'` reports ctrs's
`6.18-ctrs`, not the guest's). All runs are
`docker run --rm --cap-add SYS_NICE -v "$PWD/tests:/t:ro" alpine:3.22 sh
/t/sched-fifo-progress.sh 12`.

| kernel | config | pair | pair-sleep | saturate |
| --- | --- | --- | --- | --- |
| 6.18.58, the shipped KVER: the `Image` in the main checkout's `guest/out` (sha256 `97fbf7c…`, built 2026-11-28) | ctrs.config | 8 of 12 stalled (4 ok) | 12 ok | 12 ok (one 12-trial run also missed one at 3000 ms, host load) |
| 6.18.58 + patch 0019 | ctrs.config | 0 of 12 | 12 ok | 12 ok |
| 6.18.58 + patch 0019, second run | ctrs.config | 0 of 12 | 12 ok | 12 ok |
| 6.18.66, latest 6.18.y, patches 0001–0018 (0004 dropped, 0017 one hunk rebased: it is in 6.18.66) | ctrs.config | 8 of 12 stalled | 12 ok | 12 ok |
| 6.18.66, `CONFIG_PREEMPT_LAZY=y` instead of `CONFIG_PREEMPT_VOLUNTARY=y` | test-only config | 8 of 12 stalled | 12 ok | 12 ok |
| 7.2.15, the ctrs patches that still apply to it (0001, 0003–0009, 0011) | `CONFIG_PREEMPT_LAZY=y`, forced by 7.x's Kconfig (see below) | 0 of 12 | 12 ok | 12 ok |
| 7.3.7, patches 0001, 0003, 0005–0009 | `CONFIG_PREEMPT_LAZY=y` | 0 of 12 | 12 ok | 12 ok |

The fix build differs from that `Image` by this tree's patches, of which only
0019 touches `kernel/sched/`; the others are `virtio`, `vsock`, `net` and
`fs/fuse`, and 0018 (`fs/fuse/inode.c`, file ownership) postdates the
released binary.

The latest 6.18.y does not carry the fix, so a KVER bump does not fix this. A
7.x bump is out of scope for the ticket: since v7.0, `CONFIG_PREEMPT_VOLUNTARY`
depends on `!ARCH_HAS_PREEMPT_LAZY` and arm64 has `ARCH_HAS_PREEMPT_LAZY`, so
`ctrs.config` cannot build there unchanged (`CONFIG_MEMORY_BALLOON`,
`CONFIG_BALLOON_COMPACTION` and `CONFIG_NF_CT_PROTO_UDPLITE` are gone too), and
10 of the 18 patches do not apply to 7.3.7 (`0002`, `0004` (already
upstream), `0010`, and `0012`–`0018`).

What the guest showed (a throwaway kernel in `.work/tmp` with
`printk_ratelimited` in `wakeup_preempt()`, `__resched_curr()`, `__schedule()`,
`sched_change_end()` and `exit_to_user_mode_loop()`; never committed):

```text
CTRS20 wakeup cpu=16 p=fifo/79 donor=fifo/89 same=1 above=0 need=0 nr=3
CTRS20 sched cpu=16 prev=fifo/89 next=fifo/79 nr=2 rt_nr=2 hnr=0 mode=0
CTRS20 userloop cpu=16 pid=193 comm=fifo prio=89 ti=802 need=1 lazy=0 on_cpu=1
CTRS20 resched-skip cpu=16 curr=fifo/89 tif=1 need=1
```

The wakeup reaches `wakeup_preempt()` with the FIFO 20 waiter (prio 79) over
the FIFO 10 owner (89), in the same class, and `__resched_curr()` is asked for
the owner; early on the owner does return to user space with
`TIF_NEED_RESCHED` and schedules (the waiter runs, 5,900 times a trial), and
then the switches stop while the wakeups continue: each one sets
`TIF_NEED_RESCHED` again or is skipped by `__resched_curr()`'s "already set"
test, and the owner spins on. `pair-sleep`, whose one 1 ms sleep after the
policy change forces one schedule, never stalls. So the class change itself is
what leaves the runqueue unable to preempt later wakeups, and the change never
asks for a reschedule: `switched_to_rt()` compares `p->prio` with `rq->curr`,
which for the running task is itself, and `check_preempt_equal_prio()` returns
at once for a task pinned to one CPU.

Fix: `guest/kernel/patches/0019-sched-resched-after-a-class-change.patch`.
`check_class_changed()` asks for a reschedule when a queued task's
`sched_class` changed. It is a backport of the hole upstream closed in
`sched_change_end()` — commit `118a2cf4ced60777a2408001e2b4838fed1cea55`,
"sched/core: Call wakeup_preempt() for queued tasks during class change" (v7.3,
backported to v7.2.13) — adapted to 6.18, which has no `rq->next_class` and
dispatches `wakeup_preempt()` on the donor's class, so the running task cannot
be told apart from the woken one there. The neighbouring v7.2.6 fix
`fa02b2868420d9f33d64ddcb15ef0f96880b2a6d` ("sched/core: Fix inter-class
wakeup_preempt()") and the 7.2.13 one are both in 7.2.15, which no longer
stalls; the 6.18 line carries neither.

Verification: the patched 6.18.58 kernel is `cargo xtask kernel`'s build of
this tree (`guest/kernel/patches` 0001–0019, `Image` sha256 `6b62ec7be7c4…`,
the shipped one `97fbf7cea0fa…`), booted on a private engine; two runs of
`tests/sched-fifo-progress.sh 12` reported `pair: 12 ok, 0 stalled`,
`pair-sleep: 12 ok`, `saturate: 12 ok`, exit 0. The stock 6.18.58 kernel on an
engine of its own stalled 8 of 12 in the same session. Unverified: the 16 KiB
eram variant and the x86-64 bzImage were not built; the patch is unconditional
for every class change (an extra reschedule request, never a missed one) and
was not run against `tests/e2e.sh`.
