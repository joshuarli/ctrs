# XVMM guest protocol trial

On 2027-01-01 XVMM dead7be7e630820ab3add6d8c154526e9a8b0ed2 booted
the ctrs agent from b4d6af8 on Apple Silicon HVF. Hello reported
protocol 21 and 495392 KiB total memory. The agent returned the exact
ping nonce, then powered off on Shutdown. Two boots passed. The trial
uses the pinned XVMM kernel. The ctrs Apple kernel lacks virtio-mmio
and the 8250 console. The fixture filesystem has no journal. No host
share, guest free-space guard, ctrs fsnotify kernel extension or network
was present. This test does not qualify durability, isolation or Docker.

Use the already verified XVMM runtime and files from its qualification
kit. The harness uses an independent disk copy under scratch, a private
Unix socket under ~/.s and no controller state. Never pass the production
disk. The ARM kernel SHA-256 was
`e3544b10603acbf3db492cb52e000d22ba202cb4b63b9add027565683e11c591`.

```sh
export TMPDIR="$PWD/.work/tmp"
mkdir -p "$TMPDIR" "$HOME/.s"
F="$HOME/.cache/xvmm/files-03fa460d1d8c3a1f"
CARGO_ENCODED_RUSTFLAGS="" cargo build --locked -p ctrs-init --target aarch64-unknown-linux-musl
cargo xtask pack-guest target/aarch64-unknown-linux-musl/debug/ctrs-init "$TMPDIR/arm.cpio"
```

This direct check of Hello and ping ran with `tests/xvmm-guest.py`, last present at
ctrs 2db2ca8b. Its XSH successor below covers only the engine.

On x86-64 Alpine build the native static agent with
`cargo build --locked -p ctrs-init`, then package
`target/debug/ctrs-init` with the same pack-guest command to a new path.
Use the matching XVMM runtime, KVM admission and `vmlinux-6.1.155`
(SHA-256 `e20e46d0c36c55c0d1014eb20576171b3f3d922260d9f792017aeff53af3d4f2`).

## Docker and disposable build workers

The experimental command below builds a **trial-only** daemon. It replaces
the process launcher in that build, uses XVMM's Unix vsock convention,
and streams image layers over the copy port. Never install this binary
or point it at an existing engine root. Keep the normal build for VZ and
native Linux. The default build and Docker mount grammar are unchanged.
Do not use an all-features build for deployment.

```sh
export TMPDIR="$PWD/.work/tmp"
cargo build --locked -p ctrs --features xvmm-trial --target-dir "$TMPDIR/trial"
F="$HOME/.cache/xvmm/files-03fa460d1d8c3a1f"
sh bootstrap/buildlib-tasks tests/xvmm-guest.xsh "$TMPDIR/trial/debug/ctrs" \
  "$HOME/repos/laputa-systems/xvmm" "$HOME/.cache/xvmm/signed-4b0022dda40070cd-ed6ae1ea/xsh" \
  "$F/vmlinux-6.1.155.aarch64" "$TMPDIR/arm.cpio" "$F/laputa-root.ext2"
```

The daemon negotiates the protocol. Stock Docker pulled
Alpine 3.21 (index sha256:bc21487101ae47172509130ee1092cc273a831968d64b617776d1f69c81e42ab),
created a container with staged read-only input, started it, waited for
exit 0 and removed it. A second container read back the cache. Both
Apple Silicon HVF and Threadripper KVM passed. One HVF boot missed the
normal ten-second connection deadline. The trial build allows 90 seconds,
matching the direct probe. This has no bearing on production boot times.

On Threadripper use the pinned `runtime-f3a93bb7f20b83c7/xsh`. The trial
build turns PCI on for x86-64, since without it the pinned kernel found no
data disk. Until XVMM 4b59ed5 an x86-64 guest could not power itself off, and
these trials reset it instead. With XVMM 391380c the ordinary power-off ends the
monitor with exit 0, and ctrs no longer has the reset.

That XVMM also ends its VM when its parent dies. On Linux the parent is the
thread that started it, so ctrs now starts it from the thread that waits for it:
before, the VM was killed as soon as the request that booted it ended.

## Worker transfers on HVF

Importing a 57 MB worker input on 2027-01-02 found three faults. The ctrs
engine let its VM sleep during a long copy, fixed in 6f9598d4. XVMM 65b6252
lost virtio interrupts on HVF, so reading 16 MiB from the guest took 52 s or
timed out at 90 s, and it dropped the unread end of a stream when the guest
closed. [XVMM #3](https://github.com/laputa-systems/xvmm/pull/3), merged as
e8d7950, fixes both. With it the same read took 0.5 s. Use that revision or
later as XVMM.

## Real builds in disposable workers

`--worker DIR` stages DIR in a prepared disk, stops that guest, and copies
the disk and engine metadata for three workers, two at a time. Each worker
sends one host change in, runs `DIR/build` with no network, and applies the
results to its own host tree. The build first checks that the guest has no
`eth0`. The third worker's engine is killed with SIGKILL once the build's
cache passes 16 MiB, and its VM must end by itself. (Until 2027-01-02 the test
killed both.) It is then started again on the
same disk, must still have the cache file it synced before the kill, and builds
again. Each worker must stop cleanly, pass `e2fsck -fn`, and return the same
files.

Two builds passed on Apple Silicon HVF on 2027-01-02 with two vCPUs and 1 GiB:

| Input | Image | Result |
| --- | --- | --- |
| laputa-systems/rg 11e6e8d without `rust-toolchain.toml`, crates vendored | `rust:1-slim-trixie` sha256:80ef3a39857119e38e07dec5b547e64e0834a0454a94786fd3b4addf82d18f97 | `rg` sha256 `ada623ebc58e4a5cc49e497e2d988537ea75f487122189a3dd4879509f2f362e` |
| a private TypeScript and Vite app, pnpm 12.15.0 with a staged offline store | `node:26-bookworm-slim` sha256:91800df00693b328158b9ed5ed77eb28d63afdba500fed37789eed57dc17e214 | three files |

The same inputs built under VZ gave identical digests. The whole test took
2 min 48 s for `rg` and 4 min 48 s for the web app. Compiling `rg` took 28 s
in the third worker and 28 s under VZ. For the web app, a 390 MB input with
about 4,100 files, most of the time went on reading the volume back: 11 to 20 s
for each read, two for each workspace command, against 2 s for its build. A
whole `workspace update` of the same input took 3 to 13 s on VZ depending on
load, and a release client was no faster than a debug one. Release builds of
the engine and guest agent did not clearly help on XVMM either, but the Mac was
then too busy to tell. These are single runs, not benchmarks; under heavy load the same tests
took two to three times as long and still passed.

The `rg` test also passed on Threadripper x86-64 KVM with the pinned
runtime named above, XVMM e8d7950 and an 8 GiB disk, in 4 min. All three
workers returned sha256
`fae3b197c4a778ee86ab2b27e05383cbf33b3c5994c002c044bd332e74f26f78`.

Each worker's disk is `Writeback`. By default XVMM, like Firecracker, tells the
guest that its disk has no cache to flush, so a `sync` in a container ended in
the host's page cache. Tests that kill a VM cannot see this: only a power cut on
the host would lose the synced data, and could break the journal's order too. The
harness now asks for `Writeback` and fails when the guest does not see it. On
Threadripper KVM the monitor made 77 host `fsync` calls in a run without
`--worker`, and none before. On a Mac XSH syncs a file with `F_FULLFSYNC`, by
its source, which is stronger than what VZ is given here. No host has had its
power cut, so the drive's own part is still untested.

The disk needs a journal. The harness accepts one up to 32 GiB:

```sh
E="$(brew --prefix e2fsprogs)/sbin"
truncate -s 16g "$TMPDIR/worker.ext4"
"$E/mke2fs" -q -t ext4 -F -b 4096 -m 0 -E lazy_itable_init=1,nodiscard "$TMPDIR/worker.ext4"
PATH="$E:$PATH" sh bootstrap/buildlib-tasks tests/xvmm-guest.xsh --cpus 2 \
  --image rust:1-slim-trixie --worker DIR "$TMPDIR/trial/debug/ctrs" \
  "$HOME/repos/laputa-systems/xvmm" "$HOME/.cache/xvmm/signed-4b0022dda40070cd-ed6ae1ea/xsh" \
  "$F/vmlinux-6.1.155.aarch64" "$TMPDIR/arm.cpio" "$TMPDIR/worker.ext4"
```

For `rg`, DIR holds the source as `tree`, the output of `cargo vendor` as
`vendor`, and this `build`:

```sh
cd /src/tree
export CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target
cargo build --release --locked --offline \
  --config 'source.crates-io.replace-with="vendored"' --config 'source.vendored.directory="/src/vendor"'
mkdir -p /src/out
cp /cache/target/release/rg /src/out/rg
```

On Linux the engine, its monitors and the page cache of their disks can share
one cgroup, which limits and counts them. The `rg` workers ran under
`agent-admit --memory-max 6G` with `Writeback` disks: a peak of 4.3 GiB with two
1 GiB guests at once, 398 CPU seconds, 6.0 GB written and no out-of-memory kill.
macOS has no such limit: there only the guest's own memory and processor counts
hold a worker.

XVMM caps HVF guests at 1 GiB, so larger builds will not fit yet. The kill
covers the loss of a VM and its engine, not of the host. The web app has not
run on KVM. None of this qualifies firewall rules, a trust boundary or a sparse
disk that fills its host. No live VM memory or open connections are cloned.

## Linux ARM64 KVM on a Mac

XVMM's arm64 KVM cases need a Linux ARM64 host. On 2027-01-02 an Apple M5 Max
with macOS 27.3 supplied one as a VM, with hardware nesting and no CPU
emulation. XVMM itself did not run: at bcd151f it has no arm64 KVM backend.

- Outer guest: Virtualization.framework, two vCPUs, 2 GiB, Alpine 3.25.1 and
  its 7.3.9-0-virt kernel. `/dev/kvm` was present, and KVM reported nVHE mode,
  a GICv3 and no GICv2 emulation.
- Inner guest: the official Firecracker v1.19.0 ARM64 binary, sha256 of the
  archive `73ff6d342a3a318c8c233325dbcbc422ee40713ea174d53c190bf76cd2f6d19d`,
  booted the `vmlinux-6.1.155.aarch64` fixture with one vCPU and 256 MiB to
  userspace, then restarted and exited 0. The inner boot took about 0.2 s.

To repeat it, set `isNestedVirtualizationEnabled` on
`VZGenericPlatformConfiguration` where `isNestedVirtualizationSupported` is
true, and sign the launcher with the virtualization entitlement.
`VZLinuxBootLoader` needs the raw kernel `Image`: Alpine's `vmlinuz-virt` is an
EFI zboot file with the gzip data at the offset and size in its header.

This shows that functional arm64 KVM tests can run here. Nested results say
nothing about bare-metal speed, and the GIC and cache details differ from a
server host. Keep them apart from XVMM's native arm64 score.

## ctrs kernels

The trials above used XVMM's fixture kernels. On 2027-01-02 `tests/xvmm-guest.xsh`
without `--worker` passed with ctrs's own Linux 7.3.7 kernels, two vCPUs, 1 GiB
and a journaled 1 GiB disk, on XVMM bcd151f:

| Host | Kernel | Devices | Result |
| --- | --- | --- | --- |
| Apple Silicon HVF | `guest/out/Image`, the one VZ boots | virtio-mmio | passed |
| Threadripper x86-64 KVM | `guest/out/vmlinux-x86_64` | virtio-pci | passed |

The disposable `rg` workers above also passed with `vmlinux-x86_64` on
Threadripper KVM, with an 8 GiB journaled disk and the same inputs. All
three, including the one killed mid-build, returned the `rg` digest that the
fixture kernel gave. Both KVM tests passed again with XVMM 391380c, by the
ordinary power-off and with the worker's engine alone killed. So did the `rg`
workers on Apple Silicon HVF with `guest/out/Image` and a 16 GiB disk, returning
the digest that VZ and the fixture kernel gave there.

The trial of ctrs 67658343 on 2027-01-02 also checks the disk's size and an
interrupted shutdown. It passed on both hosts with XVMM 391380c, two vCPUs and a
1 GiB guest. The disk was a sparse, journaled 2 GiB ext4 file taking 66 MiB on
the host, and the guest's `/sys/block/vda` held exactly the file's 2147483648
bytes. Then ctrs got SIGTERM while a container was writing. Once it had begun to
stop the VM, both it and the XVMM monitor were killed. The next start found the
file that had been synced, and `e2fsck -fn` passed after it.

| Host | XSH runtime | Kernel SHA-256 | Guest archive SHA-256 |
| --- | --- | --- | --- |
| Apple Silicon HVF | `signed-4b0022dda40070cd-ed6ae1ea` | `2c95317eba834a0f3ac2351cc6c92e54e994fa1ff92aef9df148964217b440c7` | `b5353a77988bbe3b85c4b83323d5b62c56c8b9eb32ba473f79e3dd45153ec976` |
| Threadripper KVM | `runtime-f3a93bb7f20b83c7` | `8b20d77bd5256898f7b25ae2c24339e8bc5c7ee80956637788b5cf291a65ec20` | `f4adc509e95cb45ee367bb58c644fd248c59117161cb7eebe0ed031137f01d1b` |

On HVF the kernel and archive are the ones in ctrs release 67658343. Each host ran this, the Mac with
`$(brew --prefix e2fsprogs)/sbin` first in `PATH`:

```sh
cargo build --locked -p ctrs --features xvmm-trial --target-dir "$TMPDIR/trial"
mke2fs -q -t ext4 -F -b 4096 -m 0 -E lazy_itable_init=1,nodiscard "$TMPDIR/trial.ext4" 2g
sh bootstrap/buildlib-tasks tests/xvmm-guest.xsh --cpus 2 --memory 1024 \
  "$TMPDIR/trial/debug/ctrs" "$HOME/repos/laputa-systems/xvmm" "$RUNTIME" \
  "$KERNEL" "$INITRD" "$TMPDIR/trial.ext4"
```

The engine dying alone, and its VM ending by itself, is the `--worker` run above.

Build the kernels with `cargo xtask kernel`
and `cargo xtask kernel --arch x86_64`, and pass either one as KERNEL.
