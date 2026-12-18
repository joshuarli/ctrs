# Smol Studio headless shootout: first Linux preflight (2026-12-17 PT)

The [owner-triggered spike](../roadmap.md#smol-studio-headless-shootout) was
run on Linux only. **ctrs completed the Linux container smoke. Smol Studio did not reach
its Docker endpoint.** The pinned Studio app attempted to bind a
macOS-only host directory on Linux. No paired workload or timing was
obtained; the spike provides no macOS or fleet qualification.

## Pins

| Input | Pin and scope |
| --- | --- |
| ctrs planning/source | `b915f369b3a0945f47a4721238b473afcf627708` |
| ctrs binaries | Published [release-4a262b94](https://github.com/joshuarli/ctrs/releases/tag/release-4a262b94b927e57da7f7b5b7a48a554fc6af72ed), not the newer source revision. Engine archive SHA-256 `1ac4b2f6e7fee5ef07ced5d42674cd18a09a8369703ce0a76f0d2499ec998037`; init archive SHA-256 `d6c06ca0025dcf1e38df8c43786553856a5eec76361ffd61a5c640180218c1af`. The published SHA256SUMS was itself verified and both entries matched. |
| Smol Studio | Donor [d800ec81](https://github.com/smol-machines/smol-studio/tree/d800ec81505c1bc47dc66c414fbdb1fee0ec09bb). Its Cargo package says `1.0.5`; the roadmap's benchmark label is not the package version. No Linux asset was available in the observed public Studio releases. Nearby [Linux PR artifact 17181328106](https://github.com/smol-machines/smol-studio/actions/runs/50194459099/artifacts/17181328106) was built from `5cc95429b1eba400191cb85d599e86440520db11`, not the donor. Anonymous asset download returned HTTP 401. It was not substituted. |
| Smol runtime inputs | Pinned Linux x86-64 `smol 1.41.3` archive `b62dddd35f586e2fb2a990e2660dc3ec6ccdf6b631709e36e28307377654b3d9` and `smolvm 1.41.3` archive `a53803f076b7b434661fcb21fce01c73f57b45a6a66b0a90da163ab705ec2a48`; both downloaded and matched the donor lock. Their hashes are not a running Studio identity. |
| Studio's intended guest and tools | Engine image `docker@sha256:4bbc7223f81db790097c6dea42fb93e05b8fead4f0431fbe6ccaba6e8473201c`; its pinned native x86-64 archive SHA-256 `c071c37398d5b30c1e107a45503b335f3cbc7c6bf40626d0d7d615e273fd6158`. Studio Linux package lock declares Docker CLI 29.10.0, Compose 5.7.1, buildx 0.39.0; observed guest kernel, engine and BuildKit belong to a successfully started endpoint, not the lock. |

## Host and acquisition receipts

- **Dot Cloud:** Debian 13, Linux 6.18.64 x86-64. `/dev/kvm` and the cgroup
  mount are both absent, neither engine socket nor Docker CLI is installed,
  and the test process has no effective or bounding capabilities. A mapped
  user namespace can create child mount/network namespaces; doing so does
  not make KVM or a delegated host cgroup available. No privileged sandbox
  changes were attempted. The connected desktop was offline, so the
  known Threadripper path was not available.
- **Disposable Ubuntu 24.04.5 hosted runner:** Linux 7.0.0-1020-azure,
  x86-64, four assigned CPUs, cgroup v2, host Docker CLI 28.0.4.
  [Acquisition run](https://github.com/joshuarli/ctrs/actions/runs/50208322475/job/154846262622)
  verified all five release/archive inputs and inspected tar contents.
  `/dev/kvm` was mode 0660, root:kvm, and the default runner uid could not
  open it. The [separate exact-source attempt](https://github.com/joshuarli/ctrs/actions/runs/50208643727/job/154847333643)
  returned KVM API version 12 by launching an ephemeral process
  with the same non-root uid, the existing kvm gid, and dropped
  capabilities; no device, membership, or policy changes were made.
  That job also proved a private mount/network namespace for ctrs.
  The [corrected same-host smoke](https://github.com/joshuarli/ctrs/actions/runs/50209609534/job/154850582525)
  independently passed those host checks. A hosted VM is not a quiet
  dedicated scoring host.

## Initial results

| Cell | ctrs | Smol Studio |
| --- | --- | --- |
| Published downloads and checksums | Verified exact release archives and manifest. | Verified pinned CLI and runtime archives; no published Studio Linux package at the donor. |
| Host setup | Dedicated root, Unix socket and namespace verified on x86-64 Linux. | Exact donor packaged on that host; KVM API 12 accessible to the non-root process. No GUI started. |
| Headless API | Private `_ping` and stock Docker CLI `version` passed. Server identified as Ctrs, API 1.54/minimum 1.40, linux/amd64. | `--prepare-containers` exited 1: `Error: mount source not found: /private/var/folders`. No guest Docker API readiness, guest kernel report or live BuildKit identity. |
| First container | Loaded the pinned Docker archive, inspected the expected linux/amd64 image ID, ran `docker --version` in the container with `--network none --pull never --rm` (exit 0), and checked that no run-owned container remained. | Blocked before image load; no counterpart stdout. |
| Paired timings and resource metrics | Not measured. | Not measured. |

[ctrs readiness job](https://github.com/joshuarli/ctrs/actions/runs/50208906311/job/154848225388):
the exact binaries were static PIE amd64 (`ctrs`
`21b4881febb6cabf3f1d421dd4246cca3dc511c89b69cdef27b1580c05178a01`,
`ctrs-init` `422175ae97dbb3a32f011a11709827b61a02d08dfc3320462d7b4c213f5ba6fa`).
The API identified `Ctrs`, 1.54 (minimum 1.40), Linux amd64,
kernel `7.0.0-1018-aws`. This is an independent readiness proof:
the KVM preflight observed an Azure kernel on a different allocation,
so the jobs are not paired and their timings are not comparable.

### Exact same-host run

[Run 50209609534, job 154850582525](https://github.com/joshuarli/ctrs/actions/runs/50209609534/job/154850582525)
compiled the pinned donor with its upstream Linux packager. This was a
**source-built pilot**, not a publicly shipped Studio Linux release. Actual
package archive SHA-256:
`4bf11c9b1614b8a5d8c473d1bffd32ba333ae14e736ae5081c4b5034000410f5`;
its Studio ELF was
`f32809cfd145021bf537cc4c32480c75a7b08a8a351eec1006fb50f5b4dffa23`.
The exact packaging output was retained in
[artifact 17188303871](https://github.com/joshuarli/ctrs/actions/runs/50209609534/artifacts/17188303871)
(temporary retention; ZIP SHA-256
`810a317a1bdcf672aaa678344e837e5ec031424a998559bd5eba61a28c0fd566`).
The verified original runtime archive's `smolvm-bin` SHA-256 is
`9da4c325a6ecfe7bdfded82f435472a9ef10501de9d6f53098490e03c16b7008`;
the bundled `libkrunfw.so.5.5.0` was
`26678b5a5163927a2e5909b318c8e1e4b18042a5d66d72c5e79d50be15eaa8c6`.
No guest boot or guest kernel identity was observed.

The harness used the bundled Docker 29.10.0 client (build `fdd4b8e`) and
the engine-image archive in the package, SHA-256
`c071c37398d5b30c1e107a45503b335f3cbc7c6bf40626d0d7d615e273fd6158`.
ctrs loaded image config ID
`sha256:9701238475ce12ce9acc36ee0b81a162348599d701e35b99cc934a6c58439a58`.
The owned ctrs daemon was stopped before launching Studio. The runner's
preinstalled Docker socket was never used. No macOS or GUI work was run.

This is a Studio Linux setup failure, not lack of KVM on the disposable
runner. The donor defines the macOS path
[in its shared-container module](https://github.com/smol-machines/smol-studio/blob/d800ec81505c1bc47dc66c414fbdb1fee0ec09bb/src/shared_containers.rs#L19-L24)
and passes it
[unconditionally to machine creation](https://github.com/smol-machines/smol-studio/blob/d800ec81505c1bc47dc66c414fbdb1fee0ec09bb/src/shared_containers.rs#L155-L186).
The stopped-machine reconciliation also
[adds that same mount](https://github.com/smol-machines/smol-studio/blob/d800ec81505c1bc47dc66c414fbdb1fee0ec09bb/src/shared_containers.rs#L210-L219).
The harness deliberately did not create a fake host directory, patch the
donor, or substitute standalone smolvm or a runner's Docker daemon.

## Reproduce or continue

The [preflight workflow source](https://github.com/joshuarli/ctrs/blob/a4920b8a9a826452c7a310400db8de6682a06f68/.github/workflows/ctrs-smol-linux-one-shot-20261217.yml)
contains the exact downloads and checksum checks behind the acquisition result.
The [corrected scratch workflow](https://github.com/joshuarli/ctrs/blob/b16a4dc136e274f9b674bc10c7f8565266e6a5f0/.github/workflows/ctrs-smol-linux-headless-smoke-20261217.yml)
contains the exact packager and explicit-endpoint smoke commands. Earlier
scratch runs stopped before runtime testing on mismatched harness commands
(the ephemeral runner's sudo target and the Docker binary's bundle subpath);
they are not Studio product failures. The corrected run above is the result.

Next action: have upstream gate the macOS temporary-directory share on
macOS in both create and reconcile, then repeat the same Linux smoke with
a pinned corrected package. No host workaround is part of the baseline.
For a fresh Linux attempt use a disposable x86-64 host with working ordinary
KVM access and ctrs's documented native prerequisites, two dedicated engine
roots, separate HOME/DOCKER_CONFIG, and no default socket or context:

1. Read back the ctrs archive and binary hashes; start the released engine
   at its own `CTRS_SOCKET` and `CTRS_DATA_DIR`. For Studio, acquire a
   published Linux package tied to the same donor, or label a package made
   by the donor's own packager as a **source-built pilot**, not a shipped
   result. Verify its binary, bundled smolvm and kernel provenance before use.
2. With `DISPLAY` and `WAYLAND_DISPLAY` unset, run `smol-studio --prepare-containers`
   with its disposable HOME, DOCKER_CONFIG and SMOLVM_DATA_DIR. Its
   `smol` Docker context must resolve to a Unix socket owned by that
   workspace. Use the bundle's stock `docker/bin/docker` against each
   explicit endpoint, never the runner's own Docker service.
3. Establish identity and correctness before timing: both engines must
   load the same content-addressed archive, run the same container
   command, return identical checked output, and remove the run-owned
   container. Keep the guest's mount watcher, relays and builder in the
   Smol accounting even when Studio itself exits.
4. Only then score the small matched Linux cells on one quiet host. The
   existing Linux `pyramid.py`/runner lane admits `ctrs` and native
   `dockerd` only and has different cgroup attribution; do not point its
   `dockerd` arm at the Studio socket. A thin adapter should explicitly
   account for Studio's VM and helpers while keeping fixture versions and
   pairing rules. Start with cold ready, warm run/exec/remove, and one
   verified real build; no W1–W11, macOS or fleet promotion claim.

**Recommendation:** retain ctrs as the existing default. Do not infer an
engine win or migrate until both full products complete the same verified
work on the same Linux host. No production configuration changed.
