# Archive decoder output buffer experiment

Status: parked, not qualified. This branch is an experiment on top of
`e5737a20`; do not merge the 64 KiB output buffer on this evidence. The copy
fixture showed no reliable end-to-end improvement and the change adds a bounded
64 KiB allocation. Private-engine malformed and aborted-upload tests were not
run on this variant. The original issue remains open.

The hypothesis was that buffering decoded output would reduce decoder calls
caused by the client's 512-byte tar headers and 8 KiB payload reads. A single
`BufReader` around the existing in-process decoder was the only code change;
the existing input buffer and codec workspace limit were unchanged. The result
does not establish where the remaining CPU time is spent.

On Threadripper, both executables were rebuilt with identical pinned
`nightly-2026-11-09` compiler and Cargo in local image
`sha256:7825d33e5b02eb5be2b91012d7a075fa3b2068f18361fc362e5a4e08e8a42712`,
`--profile dist`, offline, one job, one CPU, 4 GiB, no extra swap and `nice 19`.
The control is original PR #30 implementation `ae9bfd0b`; its executable
SHA-256 is `252d568017a9781c9671f82018bdd0d01d2dcb8787089c5efe58ab388f808105`.
The buffered executable is
`6206ffbbb78af2a0db2d9d0f39f28490793b43953881904c1a40094b02457cb6`.
The test compared the two rebuilds, not the original release binary, because
the earlier builder image had been retired. Both are static PIE executables;
the original qualified binaries remain separate.

Six alternating pairs per format copied a 107-file, 3.1 MiB tar over a local
Unix-socket fixture. Every extracted file hash matched. The benchmark process
and descendants were pinned to one CPU and ran at `nice 19`; the 32-core host
was heavily loaded. The attached JSONL contains every observation. CPU medians
and ranges, in milliseconds, were:

| Format | Control median (range) | Buffered median (range) | Paired CPU ratio median (range) |
| --- | --- | --- | --- |
| bzip2 | 324.2 (298.2–353.9) | 311.0 (302.7–326.2) | 0.957 (0.855–1.094) |
| xz | 91.10 (86.14–95.23) | 90.00 (85.97–91.46) | 0.974 (0.942–1.048) |
| zstd | 26.81 (26.08–28.76) | 27.86 (26.02–30.60) | 1.032 (0.973–1.173) |

The reported samples overlap; elapsed time is less reliable on this busy host.
No improvement is established, so stop this experiment without promoting it.
The raw rows are `archive-decoder-buffer-measured.jsonl`, SHA-256
`e11edc609022d88148ab18898a5e41174c309c8f204feb039287aff4b3dae42f`.

The temporary fixture and binaries were at
`stuff/.work/tmp/fnd2-buffer-check/{pair,artifacts}` on Threadripper. The fixture
script `pair/run.py` SHA-256 was
`99980c2ca20be8058e0a9e1fa38691235a822a35801697a7ffc1205c22dd66b7`.
From its directory the paired measurement was:

```sh
timeout 900 nice -n 19 taskset -c 31 python3 run.py > measured.jsonl 2> measured.err
```

The uncompressed input SHA-256 was
`9b21bc355be1606fdcd4ce0f22bcb30b8cd6393ce09da6dd15b02d168f95493d`.
The bzip2, xz and zstd input SHA-256 values were respectively
`1eebd02583e262621c3272bf36a8e353e283b960ab85559ba287c76bf97a9ad1`,
`0043a69689a6ee9058d95227cc6fb231869172259f57910e28a400af2b770daa`, and
`e4398ac44fc51105324bc7067acf66e59514b8a29fe034e8488f2f10c7aab2ac`.
Those `.work` files are disposable; the tracked rows and identities preserve
the result, not the binaries or the fixture itself. To resume, reconstruct the
inputs and compare the decoder in isolation before choosing another change.
