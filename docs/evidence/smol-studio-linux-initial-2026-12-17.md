# Smol Studio headless shootout: first Linux preflight (2026-12-17 PT)

The [owner-triggered spike](../roadmap.md#smol-studio-headless-shootout) was
run on Linux only. **No comparative performance cell is qualified.** The
checks below distinguish acquisition, host readiness, and Docker API
readiness from paired workload correctness. They do not measure macOS.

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
  successfully obtained KVM API access by launching an ephemeral process
  with the same non-root uid, the existing kvm gid, and dropped
  capabilities; no device, membership, or policy changes were made.
  That job also proved a private mount/network namespace for ctrs.
  A hosted VM is not a quiet dedicated scoring host.

## Initial results

| Cell | ctrs | Smol Studio |
| --- | --- | --- |
| Published downloads and checksums | Verified exact release archives and manifest. | Verified pinned CLI and runtime archives; no published Studio Linux package at the donor. |
| Host setup | Dedicated root, Unix socket and namespace verified on a disposable Linux runner. | KVM API usable by a dropped-privilege process on a disposable Linux runner. Exact-source packaging is underway. |
| Headless API | Private `_ping` and actual Docker CLI `version` succeeded, with an empty `ps -aq`; the owned process stopped cleanly. | Not yet observed. |
| Paired workloads, lifecycle, resource measurements | Not run as a pair. | Not run as a pair. |

[ctrs readiness job](https://github.com/joshuarli/ctrs/actions/runs/50208906311/job/154848225388):
the exact binaries were static PIE amd64 (`ctrs`
`21b4881febb6cabf3f1d421dd4246cca3dc511c89b69cdef27b1580c05178a01`,
`ctrs-init` `422175ae97dbb3a32f011a11709827b61a02d08dfc3320462d7b4c213f5ba6fa`).
The API identified `Ctrs`, 1.54 (minimum 1.40), Linux amd64,
kernel `7.0.0-1018-aws`. This is an independent readiness proof:
the KVM preflight observed an Azure kernel on a different allocation,
so the jobs are not paired and their timings are not comparable.

## Reproduce or continue

The [preflight workflow source](https://github.com/joshuarli/ctrs/blob/a4920b8a9a826452c7a310400db8de6682a06f68/.github/workflows/ctrs-smol-linux-one-shot-20261217.yml)
contains the exact downloads and checksum checks behind the acquisition result.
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
