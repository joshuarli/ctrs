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
python3 tests/xvmm-guest.py --xvmm "$HOME/repos/laputa-systems/xvmm" \
  --runtime "$HOME/.cache/xvmm/signed-4b0022dda40070cd-ed6ae1ea/xsh" \
  --kernel "$F/vmlinux-6.1.155.aarch64" --initrd "$TMPDIR/arm.cpio" \
  --disk "$F/laputa-root.ext2" --scratch "$TMPDIR" --protocol 21
```

On x86-64 Alpine build the native static agent with
`cargo build --locked -p ctrs-init`, then package
`target/debug/ctrs-init` with the same pack-guest command to a new path.
Use the matching XVMM runtime, KVM admission and `vmlinux-6.1.155`
(SHA-256 `e20e46d0c36c55c0d1014eb20576171b3f3d922260d9f792017aeff53af3d4f2`).
