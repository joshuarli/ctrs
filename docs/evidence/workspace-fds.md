# Host descriptors during guest file operations

On 2027-01-01, Apple Silicon Darwin 27.3.0, installed ctrs build
`776ae9e`, private VZ guest. The probe lists the directory three times,
then holds every file open from one container. Counts are numeric FDs from
lsof while the files are open, after they are closed and after the container
is removed. They are not continuous peaks.

| Storage | Files | Daemon open | VM helper open | VM helper closed | After removal |
| --- | ---: | ---: | ---: | ---: | ---: |
| Anonymous volume | 0, 1k, 10k, 100k | 28 | 27 | 26 | 25 |
| Bind | 0 | 40 | 28 | 27 | — |
| Bind | 1k | 40 | 2028 | 1027 | 1026 |

An earlier Python version of the probe gave the same +2000 open and +1000
retained on two other fresh VMs. A second directory on one VM hit its safety
stop at 3034. This demonstrates retention across close and container removal.
It does not establish permanent leakage or an exhaustion threshold.
The live-bind arm stops at 1000 files. Do not extrapolate to 100k.

Use a fresh private ctrs daemon with `CTRS_DATA_DIR=$root/data` and
`CTRS_SOCKET=$root/probe.sock`, with root in repo-local scratch. Pull the
image through that socket, then run

```sh
sh bootstrap/buildlib-tasks bench/native/workspace-fds.xsh --maximum 100000 "$root" alpine:3.21
```

The probe refuses to pull. Stop the private daemon after the test.

## Real builds

On 2027-01-02 two offline builds ran on the same engine, from a staged
workspace and from a live bind of the same files. The workspace client was
ctrs 540eeb26. Inputs are those in
[the XVMM trial](xvmm-guest.md#real-builds-in-disposable-workers): the Rust
input has about 4,100 files and the web input about 4,100 files and 390 MB,
nearly all of it an offline pnpm store. Every pair gave identical results.

Descriptors of the VM helper, sampled with lsof about every 0.3 s during one
build of each kind:

| Build | Staged, peak | Live bind, peak | Live bind, container removed |
| --- | ---: | ---: | ---: |
| Rust | +1 | +2070 | +2070 |
| Web | +1 | +3938 | +3941 |

Five more builds from the same bind directory added about ten descriptors, so
the helper keeps them per file rather than per run.

Elapsed time, staged over live bind, in five interleaved pairs. Staged time
includes the import, the build and the apply. The host was busy, so only the
ratios are evidence. The absolute-time gate is deferred.

| Build | Cold, median (range) | After one host change, median (range) |
| --- | ---: | ---: |
| Rust | 1.05 (0.85 to 1.85) | 1.11 (0.95 to 1.81) |
| Web, dependencies in the workspace | 5.16 (1.91 to 5.60) | 3.75 (3.51 to 5.96) |
| Web, dependencies in their own read-only volume | 0.49 (0.46 to 0.62) | not measured |

The Rust difference is within the spread. The last row leaves out the one
import of the dependencies, and its live-bind arm also bound them. Keep
dependencies out of the workspace.

## First fleet build

The [rg](https://github.com/laputa-systems/rg) fork's `make linux` is the first
build to choose staged workspaces. It builds the release's static ARM64 Linux
binary, with PCRE2, from a copy of the checked-out commit. On 2027-01-02, with
the ctrs of 81cca2b2, a build from a workspace added one descriptor to the VM
helper. A build from a live bind took it from 51 to 2389. With the same cache
paths both gave the same binary, sha256 `ff92c184…`.

After the live-bind build the helper still held 1635 descriptors, and later 870,
so it does release some over time. The first workspace build took 102 s and a
second, with its cache volume, 64 s, on a busy host. A build stopped with
SIGTERM left no container and no workspace volume.

## Full guest disk

`tests/xvmm-guest.xsh` without `--worker` fills a small guest disk and updates a
workspace on it. It uses XVMM because there the disk is a file of fixed size. On
a 1 GiB disk an `import` and an `update` failed with "No space left
on device" and the host tree was unchanged. The import removed its volume. Once
space was freed the same `update` finished and the contents matched. Never fill a VZ
guest for this: its disk can grow to 1 TiB and takes the Mac's space.
