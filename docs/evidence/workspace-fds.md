# Host descriptors during guest file operations

On 2027-01-01, Apple Silicon Darwin 27.3.0, installed ctrs build
`776ae9e`, private VZ guest, two open/close cycles per size. The probe
traversed the directory three times before each open. Counts are numeric
FDs from lsof at synchronized barriers, not continuous peaks.

| Storage | Files | Daemon | VM helper open | VM helper closed | After removal |
| --- | ---: | ---: | ---: | ---: | ---: |
| Anonymous volume | 0, 1k, 10k, 100k | 32 | 26 | 26 | 25 |
| Bind | 0 | 44 | 27 | 27 | — |
| Bind | 1k | 44 | 2027 | 1027 | 1026 |

The first run with another fresh VM showed the same +2000 open and
+1000 closed deltas. A second directory on that VM hit the safety stop
at 3034. This demonstrates retention across close and container removal.
It does not establish permanent leakage or an exhaustion threshold.
The live-bind arm stops at 1000 files. Do not extrapolate to 100k.

Use a fresh private ctrs daemon with `CTRS_DATA_DIR=$root/data` and
`CTRS_SOCKET=$root/probe.sock`, with root in repo-local scratch. Warm
that socket with a single container using the image below, then run

```sh
python3 bench/native/workspace_fds.py "$root" python:3.13-alpine --maximum 100000
```

The local image ID was
`sha256:2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e`.
The probe refuses to pull. Stop the private daemon after the test.
