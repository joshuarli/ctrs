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
