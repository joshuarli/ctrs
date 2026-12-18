# Qualification of release-4a262b94 (2026-12-18)

[`release-4a262b94b927e57da7f7b5b7a48a554fc6af72ed`](https://github.com/joshuarli/ctrs/releases/tag/release-4a262b94b927e57da7f7b5b7a48a554fc6af72ed)
(2026-12-09) from its published artifacts, as
[release qualification](../development.md#release-qualification) describes,
compared with the `release-772088ff` baseline in the roadmap's Status.
No host was moved to the release, no live engine was touched, and no usr pin
changed. Every engine here was a disposable one with its own data, state and
socket.

## Result

| Cell | Result | Candidate against reference | Baseline `release-772088ff` |
| --- | --- | --- | --- |
| macOS arm64, m1-max | qualified, 0 blockers | e2e 626 passed, 0 failed, 0 skipped (candidate only); semantics 968 / 4 / 1 against 938 / 33 / 2; restart 4 / 0 / 0 against 4 / 0 / 0 | e2e 625 / 0 / 0; semantics 966 / 7 / 1 against 939 / 33 / 2; restart 4 / 0 / 0 |
| Linux amd64, threadripper | one blocker, a rate limit; no run completed with the fixed harness | e2e 592 / 0 / 34 against 559 / 16 / 43; semantics 944 / 21 / 8 against 939 / 26 / 8; restart 4 / 0 / 0 against 4 / 0 / 0 | e2e 583 / 8 / 34 against 558 / 16 / 43; semantics 943 / 23 / 8 against 938 / 28 / 8; restart 4 / 0 / 0 |
| ARM64 images under emulation | unavailable | not run | 24 of 24 |
| Linux arm64 | unavailable | not run | not run |

Counts are passed / failed / skipped. The release is not worse than the
baseline in any suite that ran. The Linux cell's one blocker is a registry
refusal, not a candidate failure (below), and the two cells that did not run
are blocked by this host, not by the release.

## Artifacts and tools

The four archives used, from the release's `SHA256SUMS`, which the pin matched:

```
509bdb22eba03ed82601b2d3859903d63c49b6594470c23f9d35268ddb49533c  ctrs-aarch64-apple-darwin.tar.xz
a3d7662972ecf4a763a7ee6bf6f126e78702e4353cdc3c6c84a9d8eb2a4f87b0  ctrs-guest-aarch64.tar.xz
d6c06ca0025dcf1e38df8c43786553856a5eec76361ffd61a5c640180218c1af  ctrs-init-x86_64-unknown-linux-musl.tar.xz
1ac4b2f6e7fee5ef07ced5d42674cd18a09a8369703ce0a76f0d2499ec998037  ctrs-x86_64-unknown-linux-musl.tar.xz
```

| Item | Identity |
| --- | --- |
| Assets | fetched with `qualify_release.py fetch --pin ~/usr/tools/sync/ctrs.pin.json` on both hosts; each tar.xz matched `SHA256SUMS` and the pin: the four archives used are listed above |
| macOS binary | `ctrs 0.0.0, build 4a262b9`, sha256 `0f5f3d999fe580bbae103eb6e88f5e9c59e792838dce07b602d273020d4de257`, ad-hoc signature with the virtualization entitlement verified by `fetch` |
| Guest | `Image` `67201a12a90ea3fd67e7b6f5e84994a104f07e3c58c8759fb98e59a5fd9b8fca`, `initramfs.cpio` `a697009d284fefb6c60b57302162431abc0debf57bea496d459978162367624d` |
| Linux binary | `ctrs 0.0.0, build 4a262b9` (musl, x86_64), run as root in a privileged container |
| Harness | run 1 of each cell on `origin/main` `37c9b22` (m1-max: `cc4566e`, whose `tests/release` is identical); the later runs on this branch at `52fe15e`, whose `qualify_release.py` prints the Docker Hub budget and whose `compat-semantics.sh` pulls the image before the identity checks |
| m1-max | Apple M1 Max, 64 GiB, macOS 27.2.1 (26B131); Python 3.15.2; private engines with 4 CPUs and 8 GiB; the owner's live `ctrs daemon` processes and the other lanes' engines were left alone |
| macOS CLI | Docker CLI 29.9.2 (`/opt/homebrew/bin/docker`), Compose v5.5.0 and buildx v0.39.0 release binaries (`6777710e5a5db5709e5f4b5985844e74b73cc1a6123e3a6690b6ababf2deaf51` and `0190e4b9c85510974290f9a597e86c4d8200be782aeaa3df7d756ab4423d6b2d`), verified with `shasum -a 256 -c` against the digests in [client-compatibility](../client-compatibility.md), passed as `--plugins` |
| macOS reference | Docker Engine in a devbox (`examples/devbox`) on the candidate's guest kernel |
| threadripper | Linux 7.2.9-2-stable x86_64, 32 CPUs, 60 GiB; Python 3.15.1; the host Docker Engine 29.9.0 (containerd v2.4.1, runc 1.5.2) at `unix:///var/run/docker.sock`, reached by `ctrs client` (`0.0.0, build 772088f`) as `docker`; the cell's containers carry Docker CLI 29.5.2 |
| Linux reference | Docker Engine in a privileged devbox container on the host's kernel; threadripper's kernel lacks the io controller (CTRS-214), so the blkio checks fail on both engines |
| Base images | one `--images` archive per architecture (`images-arm64.tar`, 330,757,632 bytes; `images-amd64.tar`, 333,004,288 bytes), made by the first run from `public.ecr.aws/docker/library` |

## macOS arm64 (m1-max)

Run 1 (harness `cc4566e`; `--plugins` left at its default): e2e 620 / 6 / 0,
semantics 966 / 6 / 1 against 938 / 33 / 2, restart 4 / 0 / 0 against
4 / 0 / 0; blockers `compose-up`, `compose-port`, `compose-dns`, `compose-ps`,
`compose-down`, `compose-multi-net`, `api-images-manifest-identity-1.54` and
`api-image-identity-1.53`.

- The six compose blockers are the host, not the release. `~/.docker/cli-plugins/docker-compose`
  on m1-max is a symlink to `/Applications/OrbStack.app/…/docker-compose`, which is gone, so
  `docker compose` answered `unknown shorthand flag: 'p' in -p`. `qualify_release.py` does not
  check that a plugin runs (filed as CTRS-252).
- The two identity blockers are CTRS-242: with `--images` the suites' `alpine:3.23` is loaded, not
  pulled, and ctrs's builder does not record a pull source the way Docker's BuildKit does.

Run 2 (branch `52fe15e`; `--plugins` the pinned Compose and buildx; `--suite e2e --suite semantics`)
reads **qualified**: e2e 626 / 0 / 0; semantics 968 / 4 / 1 against 938 / 33 / 2; no blockers. The four
checks that fail on both engines are `pull-missing-tag-status`, `pull-no-credentials-status`,
`pull-wrong-credentials-status` and `push-all-tags-pushed`. The reference alone fails 29 (bind
propagation and recursive read-only binds, xz imports and copies, procps `top` output, `host-root-shared`,
`start-bind-source-gone`), the same families the development doc lists. Docker Hub budget: 80 of 100
anonymous pulls left before the cell, 65 after. The identity pair passes with the pull added, which
closes CTRS-242 on this cell.

## Linux amd64 (threadripper)

Run 1 (base harness `37c9b22`, the full cell, ECR archive made by the same run):

- e2e candidate 592 / 0 / 34, reference 559 / 16 / 43; no blocker. The 16 reference-only failures are
  `dns-user-net-names`, `ipv6-aaaa`, the `mp-*` multi-platform checks, `port-shared-with-*` and
  `version-server`.
- semantics candidate 944 / 21 / 8, reference 939 / 26 / 8. One blocker, `pull-other-architecture`:
  `public.ecr.aws limits how many pulls it serves … HTTP 429 … Rate exceeded` on the candidate's
  pull of `hello-world`; the reference pulled it later in the run. Twenty checks fail on both
  (bind propagation, device throttles, `push-single-platform`, `push-all-tags-without-latest`,
  `ulimit-inspect-none`); six fail on the reference alone (`bridge-*`, `network-icc-*`,
  `failed-start-names-gone`, `ulimit-nofile-default`). The identity pair passed on this cell
  without the fix.
- restart 4 / 0 / 0 on both.

Reruns of the semantics suite alone with the fixed harness did not complete:

- Run 2 and run 3: the candidate's suite ended at an ECR pull with HTTP 429 (`pull and push`,
  then `image sizes`), counted as "did not finish". I stopped both runs; the cleanup left no
  container or volume behind. A burst of 40 anonymous manifest requests to
  `public.ecr.aws` from this host answered 429 for 8 of them while the Docker Hub budget stayed at
  100 of 100 (filed as CTRS-253).
- Run 4 (`--min-free-gib 30`, because the host's free space was 32 GiB):
  the candidate's suite finished, 943 / 23 / 8, then the reference container could not start:
  `adding interface … to bridge docker0 failed: Device does not exist`. The host's `docker0` bridge
  vanished at about 08:53 UTC, when another lane started a second `dockerd` (pid 12953, under
  `.work/wt/inspect-fields`) on this host; the candidate's own DNS failed in the same minute
  (`lookup registry-1.docker.io: no such host`), so its identity checks and the new pull step
  failed for that reason and say nothing about the release. The host `dockerd` (pid 22124, up since
  1 December) cannot start a container on the default bridge until `docker0` is recreated, which
  needs a restart of an engine I may not restart. The other lane's `dockerd` was still running when
  I stopped.

Docker Hub budget on this host: 100 of 100 before the cell and when it stopped, in run 4.

## Emulation and Linux arm64

- ARM64 images under emulation: **unavailable**. `tests/arm64-build.sh --case compatibility` runs its
  isolated engine as a container of the host Docker Engine, which cannot start one on its default
  bridge (above), and the root filesystem had 25 GiB free, 5 above the 20 GiB line where I stop a cell.
- Linux arm64: **unavailable**. No ARM64 host has a Docker Engine that is not ctrs.

## Harness tickets closed by this lane

| Ticket | Proof |
| --- | --- |
| CTRS-236 | `make test-release`: the budget reader against a local stand-in and the Linux cell's budget lines on a fake Docker host; m1-max run 2 printed `80 of 100` and `65 of 100`, threadripper run 4 `100 of 100` |
| CTRS-242 | `tests/release/test_semantics_identity.py` fails on the base and passes; the macOS cell's two blockers (run 1) are gone (run 2) |
| CTRS-226 | with `CTRS_IDLE_SECS=5` on a private engine of this release the old `tests/watch-recovery.sh` fails `cap: missing degradation log` (exit 1), the new one passes (exit 0); the guest-created inode identity check held in 115 of 115 runs |
| CTRS-227 | `conformance/fixtures/netns-localnet.sh` passes on guest kernel 7.3.7; its comment and README now describe that kernel |

## Not proven

- The Linux amd64 semantics suite has no complete run with the fixed harness, and no run has the pull
  step and a healthy network together; the macOS cell does.
- Emulation has no run for this release.
- `pull-other-architecture` on the Linux candidate is attributed to the ECR rate limit from the
  429 in the log, and the reference passed the same check; one run does not show it never fails
  otherwise.
- The inode-identity flake has no control: no kernel without patch 0020 was available, so 115 passes
  say it is gone, not that 0020 is why.
- No host was upgraded; which hosts run `release-4a262b94` is not recorded here.
