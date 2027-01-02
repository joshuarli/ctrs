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
