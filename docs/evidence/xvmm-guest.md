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

On Threadripper use the pinned `runtime-f3a93bb7f20b83c7/xsh` and
`--pci`. Without PCI, the pinned x86 kernel entered init but exposed no
data disk. With PCI, the first KVM guest answered ping and halted, but
the monitor stayed alive. The ordinary engine forced a stop after 10 s.
With the explicit x86-only `ctrs.xvmm_reset=1` kernel argument the agent
syncs and requests i8042 reset instead. XVMM exits on that event. The
standalone probe then passed through clean monitor exit. Remove this
opt-in when the board can power off through the ordinary guest path.

On macOS add `--worker DIR` to clone a stopped prepared disk twice with
`clonefile`. Each branch gets its own copy of the engine metadata.
DIR contained `src/su-exec.c` from usr commit
`6d5e01650368ee3903345623da21badc8bed8611` as `su-exec.c` and an
`apks/` subdirectory from `apk update && apk fetch -R -o /apks gcc musl-dev`
in a separate Alpine 3.21 ARM64 container. GCC was 14.2.0-r4 and musl-dev
1.2.5-r12. The packages were signed, but the repository index is mutable.
Both sequential branches saw the prepared cache without a worker binary,
compiled the same C source offline, verified UID 1234 and wrote separate
cache values. The test checks the absence of eth0 with network disabled.
It does not qualify concurrent workers, firewall rules, or a trust boundary.
No live VM memory or open connections are cloned.

## Worker transfers on HVF

Importing the 57 MB worker input on 2027-01-02 found three faults. The ctrs
engine let its VM sleep during a long copy, fixed in 6f9598d4. XVMM 65b6252
lost virtio interrupts on HVF, so reading 16 MiB from the guest took 52 s or
timed out at 90 s, and it dropped the unread end of a stream when the guest
closed. [XVMM #3](https://github.com/laputa-systems/xvmm/pull/3) at 5df2e3b
fixes both. With it the same read took 0.5 s, and `--worker` passed on both
disk branches in 35 s with the 57 MB import. These are single runs on a busy
Mac, not benchmarks. Until that change lands, pass its checkout as XVMM.
The KVM engine run has not been repeated with this harness, which requires
the monitor to exit cleanly.
