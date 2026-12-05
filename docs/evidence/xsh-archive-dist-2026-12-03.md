# XSH archive reader: x86-64 musl distribution qualification

The comparison uses baseline `4e106d04856a93863c73c59fdccd143e22664df7`
and candidate `ae9bfd0b29ff938f9356a5f74b7dd0beeabea076`. Both were built
from Git archives with their own committed `Cargo.lock`, using
`cargo build --locked --offline --profile dist -p ctrs -p ctrs-init`. The
November 9, 2026 Rust nightly reported rustc `1.102.0-nightly`
(`5b7b37aefcb5b2fba3c2392bc9065b9e4602d494`). The release image used the
repository Dockerfile and its pinned toolchain, with one CPU, 4 GiB memory,
no additional swap, and no network. Kache initially fell back to local rustc
for some baseline crates because its runtime directory was not private to the
container user. Correcting that directory enabled the daemon for the remaining
baseline and candidate compilations.

| Artifact | Baseline bytes | Candidate bytes | Baseline SHA-256 | Candidate SHA-256 |
| --- | ---: | ---: | --- | --- |
| `ctrs` | 10,487,680 | 10,774,424 | `d29e98dfd1941590d8e55f2b5281b1be510356502f73a56db2268f4505af468d` | `fe46dbc58398cce958846cabd585408c667e36d3e75bd66f7699952810922745` |
| `ctrs-init` | 1,897,536 | 1,897,536 | `286c2beec03ad1371918bf8724687519122d7d0ed964af6506fadc7aa984cde3` | `286c2beec03ad1371918bf8724687519122d7d0ed964af6506fadc7aa984cde3` |

The candidate `ctrs` is 286,744 bytes larger, or 2.73%. All four files are
stripped x86-64 static PIE ELF executables. Their program headers contain no
`INTERP`, and their dynamic sections contain no `NEEDED` entries.

The private-engine fixture imported and copied bzip2, xz and zstd archives
with both distributions. It checked the bzip2 and xz truncated-input
responses, rejected an aborted upload and confirmed the container stayed
usable. With the candidate, PATH supplied failing codec stubs and the process
trace showed no `bzip2`, `xz` or `zstd` execution. The stalled-upload fixture
observed and reaped each baseline codec child. The candidate had no codec
children. Both released their API threads after disconnection and responded to
a subsequent ping. The private engines and temporary state were isolated.

## Repeat

Use a Linux x86-64 host with the pinned November nightly, the release Docker
image, the locked Cargo registry and Git inputs cached for offline builds, and
a Docker-compatible ctrs socket at `/run/ctrs/docker.sock`. The builder image
must be available locally as `fnd2-ctrs-dist-builder:4e106d04`. In an empty
scratch directory, stage both Git archives as `base` and `candidate`, place the
warmed Cargo home in `cache`, and copy
`tests/qualification/xsh-archive-dist-pair.sh` into that directory. Run
`sh dist-pair.sh` there. The script binds the host Cargo registry read-only,
uses separate targets and one shared Kache cache, writes the binaries and ELF
reports under `artifacts`, and records each build log. Set the Kache runtime
directory owner to the container user and its mode to `0700` before running.

For each artifact directory, set `BIN` to the directory, `FIXTURES` to
`crates/ctrs/tests/fixtures/archive-codecs`, `ROOTFS` to a root filesystem tar
containing `/bin/busybox`, `IMAGE` to the cached native musl toolchain image,
and `MODE` to `baseline` or `candidate`. Run
`tests/qualification/xsh-archive-private-engine.sh`. It creates a privileged
network-isolated test container and requires `strace`, `rg`, and Python in the
mounted host `/usr`. The test image used here was
`ghcr.io/joshuarli/musl-toolchain@sha256:f088acc11e8573ebee6a0b15c151c1f172ad5dfe902eea0d821830048035b8dd`.

For the stalled-upload test, run `tests/qualification/xsh-archive-stall.py`
inside the same kind of privileged, network-isolated test container, with the
artifact directory mounted at `/qual-bin`, the codec fixtures at
`/qual-fixtures`, and writable tmpfs mounts at `/probe` and `/var/lib/ctrs`.
Pass `baseline` or `candidate` as its argument. The Python fixture starts and
stops its own private daemon. These checks do not qualify ARM64 or every
corruption and cancellation case.

## Malformed uploads

On the private x86-64 Linux daemon, baseline `4e106d04` and candidate
`ae9bfd0b` each received twelve malformed archive uploads: a damaged header,
a changed payload byte, half truncation and last-byte truncation, for each of
bzip2, xz and zstd. Both builds answered every upload with HTTP 500. The
diagnostic text differs because the decoders differ. Eleven cases left the
same files behind on both builds; last-byte truncation can leave an extracted
file with either. The endpoint still permits partial extraction before it
reports an invalid stream.

In the twelfth case, a bit flip at the midpoint of `copy.tar.xz`, the
baseline left an empty `/x` directory and the candidate created no `/x`.
Each build behaved the same way in five of five runs. The owner accepted the
candidate's behaviour on 2026-12-05.

## Native ARM64 runtime

Candidate `ae9bfd0b29ff938f9356a5f74b7dd0beeabea076` was cross-compiled on
x86-64 Linux using the release workflow image
`messense/rust-musl-cross:aarch64-musl@sha256:02e790506c5f15a533bc05b3af8719b16a8a2314480f6f0fdc0166432035d9b4`.
The image reported stable rustc 1.96.1. Dependencies were fetched first, and
the successful `cargo build --locked --offline --profile dist --target
aarch64-unknown-linux-musl -p ctrs -p ctrs-init` ran with network disabled,
one CPU and a 4 GiB memory limit with no additional swap. The source and
Cargo lockfile were the candidate's Git archive. The original 30-minute
client timeout did not stop the healthy container, so a separate bounded
watchdog was attached. The build finished in 35 minutes and 11 seconds.

Both outputs were stripped static AArch64 ELF files with no `INTERP` or
`NEEDED` entries. `ctrs` was 8,787,128 bytes with SHA-256
`f252d560cf9ccbddc96fbc019c2398a41bcd0f34b12b972098353e76a307fc4e`.
`ctrs-init` was 1,708,384 bytes with SHA-256
`75fbb364c3eb283434f06b6e73e8d26afd693f5d89ee4445baaf164611b1a1ff`.
The copied binaries had the same hashes on the native ARM Linux VM.

The VM ran those binaries in a separate privileged, network-disabled container
with one CPU and a 1 GiB memory limit. Its private daemon imported and copied
all three archive formats. Each copied file contained `hello c7` followed by a
newline. PATH contained failing codec stubs and none ran. The input SHA-256
values were `3c1d5513f246e9b23aa20227a0425f10feb1bac2f135825b2472c78cb7f003e0`
for bzip2, `05be81a5dbee11709913ea7c1be7c76ef00d910103d23d09bcf9134adcb3e944`
for xz, and `29a9a862d7aebb93540f5b95d7093c33e106ac34461f420442d59908abbfa95c`
for zstd. The native BusyBox rootfs tar had SHA-256
`1499ba22ce6fbe60c4c09eac02ccad1e753e434bd9833209b2a8577ddf0ae276`.
The test did not observe process creation with strace.

The copied file's SHA-256 was
`7d7e52c2c718259b809eadae4b925c2f6b9a6df88152dd843f48c6dcfbdfcad8`
for each format. Half-truncated uploads of all three formats returned HTTP 500.
An upload that advertised more bytes than it sent timed out and disconnected;
the daemon and target container remained responsive. This ARM check did not
inspect API threads after disconnect or use strace.

To repeat the native fixture, set `BIN` to the directory containing the two
ARM binaries, `FIXTURES` to the archive-codecs fixture directory, `ROOTFS` to
the native BusyBox rootfs tar, and `GUEST` to
`tests/qualification/xsh-archive-arm-guest.sh`. Bind these host paths into a
private test container with an ARM Linux image that provides BusyBox and curl:

```sh
docker run --rm --pull=never --network none --privileged --cpus 1 --memory 1g \
  --tmpfs /var/lib/ctrs:size=256m --tmpfs /qual:size=128m \
  -v "$BIN:/qual-bin:ro" -v "$FIXTURES:/qual-fixtures:ro" \
  -v "$ROOTFS:/qual-rootfs.tar:ro" -v "$GUEST:/qual-script:ro" \
  --entrypoint /bin/sh "$IMAGE" /qual-script
```

The VM used the pre-existing ARM image with ID
`sha256:29e419865498d86fab925b41058bb269624e8ee563ad78faa2fe0ff2dd366026`.
The guest script starts and stops its own daemon. Inspect its output rather
than relying solely on the Docker client's exit status.

## Native macOS daemon and client

The decoder is part of the Darwin executable: `archive_decode` is compiled
for Unix, and both the daemon's archive handlers and native client's
`unpack_stream` call it. The ARM Linux guest test does not cover those paths.

On m1-max, the candidate Git archive was built natively and offline with the
November 9 nightly, `cargo build --locked --offline --profile dist -p ctrs
--target aarch64-apple-darwin` and one Cargo job. The build finished in 2
minutes 59 seconds. Before signing, its SHA-256 was
`f1e1b1bdfc69fd4b5d1b29d017eebd42a42b62e985ce48c924edff551af4f8ae`.
The binary was ad-hoc signed with the repository's virtualization
entitlement and verified with `codesign --verify --strict`. The signed Mach-O
was 8,365,280 bytes with SHA-256
`ee87a9c882872440be296d5854a62bc3229b6d16263c474059e66decbd307465`.

The signed candidate started a private macOS daemon with a unique socket,
state and data directory and a cloned sparse guest disk. It booted a separate
ARM Linux guest with one CPU and 1,024 MiB. The resident daemon was left in
place and remained responsive. Through that private daemon, compressed
bzip2, xz and zstd imports and uploads succeeded. The native macOS client
copied the resulting files from the actual guest. Each output matched the
SHA-256 `7d7e52c2c718259b809eadae4b925c2f6b9a6df88152dd843f48c6dcfbdfcad8`.
Half-truncated uploads of all three formats returned HTTP 500. An incomplete
upload timed out and disconnected, and both the private daemon and target
container remained responsive. Codec stubs in the daemon's PATH were never
invoked. The guest and daemon shut down after the test.

The real daemon returned an uncompressed archive on copy-out. To exercise the
native client's separate compressed-response decoder, an isolated Unix-socket
fake engine supplied each of the three compressed archives to the same
candidate `ctrs client cp`. All outputs matched `hello c7` followed by a
newline, and codec stubs in the client's PATH were never invoked. This fake
engine case does not replace the private-daemon test. Neither Darwin test
traced every process creation or inspected API threads after disconnect.

To repeat the private-daemon test, set `BIN` to the signed candidate, `GUEST_DIR`
to the installed guest assets, `FIXTURES` to the archive-codecs directory,
`ROOTFS` to the native ARM BusyBox rootfs tar, and `WORK` to a nonexistent
scratch directory. Run `tests/qualification/xsh-archive-darwin.sh`. It creates
a private APFS clone of the guest disk and does not use the resident daemon's
socket or data. To repeat the compressed-response client check, run
`python3 tests/qualification/xsh-archive-darwin-client.py "$BIN" "$FIXTURES"`.

## Linux client copy cost

On Threadripper the candidate used more CPU for bzip2 and xz when copying a
3,287,040-byte tar containing the baseline client's source tree. All 36 copies
reproduced the same 107 paths and SHA-256 file contents (3,196,013 file bytes).
On 2026-12-05 the owner accepted the bzip2 and xz ratios below, measured on a
busy host, without further measurement.

| Format | Compressed bytes | CPU ms, baseline / candidate | Paired CPU ratio, median (range) | Wall ms, baseline / candidate | Peak RSS KiB, baseline / candidate |
| --- | ---: | ---: | ---: | ---: | ---: |
| bzip2 | 626,266 | 200 / 274 | 1.37 (1.23–1.50) | 206 / 282 | 6,788 / 9,986 |
| xz | 612,056 | 64 / 82 | 1.28 (1.16–1.37) | 57 / 89 | 9,340 / 10,616 |
| zstd | 815,623 | 28 / 24 | 0.86 (0.81–1.00) | 23 / 28 | 6,914 / 8,584 |

Each side column gives the median over six runs. The host was busy. Only the
paired CPU evidence supports a timing decision here. The zstd spread is too
wide to claim an improvement. Peak RSS is the maximum for an individual
process in the command tree. It does not measure simultaneous total memory.
A separate instruction count increased from 312 to 438 million for bzip2
and from 138 to 154 million for xz. Separate syscall traces recorded fewer
calls with each in-process codec. These measurements do not identify the
responsible decoder routine.

To repeat with the distribution executables above, generate the tar with
`git archive --prefix=x/ 4e106d04856a93863c73c59fdccd143e22664df7 crates/ctrs/src`.
Its SHA-256 is `9b21bc355be1606fdcd4ce0f22bcb30b8cd6393ce09da6dd15b02d168f95493d`.
Compress once with BusyBox 1.38.0 bzip2, XZ Utils 5.8.4 and Zstandard 1.5.7,
using each command's default compression. For each format, serve those exact
bytes in memory on the archive GET of a Unix socket, using the directory
metadata and request sequence in `tests/qualification/xsh-archive-darwin-client.py`.
Allow the baseline to use its installed codecs. Run `ctrs client -H unix://<socket>
cp web:/x <fresh-directory>` once per side in six pairs, reversing first side
each pair. Include the client and its reaped children in user and system CPU.
Time only the command; verify every output path and hash against the source
tar after it exits. The reference environment used BusyBox time's `%M` for
RSS and separate untimed `perf stat -e instructions:u` and `strace -f -c` runs.

## Merged revision

PR #30 merges with xsh-codec pinned to the `xsh-codec-v0.1.0` tag, commit
`cd136a885845cf6b5acbc090393ca59e2aa68a53` on XSH master, in place of the
qualified `b2a6e802`. Under its default `full` feature the release builds
the same bzip2, xz and zstd decoders. Its other changes are zstd encoder
buffering and a gzip-only feature set that ctrs does not enable.
