# Hickory DNS integration

The guest resolver (`ctrs-init`) and the host relay (`ctrs`) share `ctrs-dns`,
which uses `hickory-proto` from owned revision
`bd37cafbdd86112a6da32878f8c9bab22e14377e` with default features disabled and
`std` enabled. It now takes the same library as the registry package
`laputa-hickory-proto` `=0.26.3` from `mycrates`
(`https://crates.17166969.xyz/current/registry/`), built from Hickory tag
`laputa-v0.26.3-1` (`b0814789`). Every Rust source file this build compiles
is byte-identical to `bd37caf`; the package differs only in its manifest
(the owned package name, `[lib] name = "hickory_proto"`) and in one doc comment
in `src/dnssec/mod.rs`, a module compiled only with a DNSSEC feature. It decodes the question of each query, builds the local A and
AAAA answers for container names, host names and aliases, and builds the
SERVFAIL reply the relay sends when no Mac resolver answers. The hand-written
question parser, the answer builder in `ctrs-init` and the SERVFAIL builder in
the daemon are gone. The question bytes of a query are kept for forwarding, so
an unknown query type and EDNS bytes reach the upstream resolver unchanged. The
relay continues to select host and VPN resolvers from the system configuration.
What stays byte-level is the header check on datagrams that are forwarded
unchanged: the query's QR and opcode bits in the relay, a reply's ID and QR bit,
and its question bytes compared with the pending query's.

The encoder test compares the answer for `web` with the exact packet the
removed builder produced: the query's ID and question, flags `0x8180`, one
A record named by a compression pointer, TTL 600. The forwarding test compares
the relayed answer byte for byte. The SERVFAIL test covers a query with a
mixed-case name and an EDNS record, which must keep its ID and question and
drop the additional section.

## Requalification

Commit `56f59830` (branch `feat/fnd7-hickory-dns` with main `2c3528a5` merged).
Linux runs used the canonical musl toolchain image
`ghcr.io/joshuarli/musl-toolchain@sha256:5f6f992eb3c671fde7f41bdd93b07da10ba96bb5a476d99544ad21d6f0dfe9f7`
(cargo nightly-2026-11-09) as root, with the dependencies fetched first and the
tests run in a container with `--network none`, `--tmpfs /tmp:exec` and the
CPU and memory bounds below. The guest tests are
`cargo test --offline --locked -p ctrs-init --bin ctrs-init dns::` and the host
tests `cargo test --offline --locked -p ctrs --bin ctrs daemon::dns::`.

| Target | Host and bounds | Guest tests | Host tests |
| --- | --- | --- | --- |
| x86-64 musl | threadripper, `--cpus 8 --memory 16g` | 13 passed | 4 passed |
| arm64 musl | docker on m1-max, `--cpus 4 --memory 8g` | 13 passed | 4 passed |

The 13 guest tests cover compressed and truncated questions, local name
lookup on every network, host names, UDP forwarding with a fresh source port
per query, response matching, the per-client limit, a failed start, the
relay back-off and the host relay's reply. The four host tests cover resolver
selection (`/etc/resolver` and `resolv.conf`), the first answering resolver,
standard-query screening and the SERVFAIL reply. `cargo clippy --all-targets -- -D warnings` for
`ctrs-dns`, `ctrs-init` and `ctrs` is clean on arm64 musl.

## macOS private engine

On m1-max (macOS 27.2, ARM64) `tests/qualification/dns_darwin.sh` ran a private
daemon and guest with one CPU and 1 GiB. The candidate was built there with
`CARGO_ENCODED_RUSTFLAGS= cargo xtask all` (nightly-2026-11-09) from the
commit above. The kernel and data disk are the installed guest's; the
initramfs holds the candidate `ctrs-init`. `ROOTFS` was the exported
`oci.17166969.xyz/fleet/alpine` root filesystem. It exited 0 and printed
`DNS_OVERRIDE_RECEIVED 31 bytes` and `DNS_NAMES_AND_ALIAS_OK`.

It resolved a container name and its alias to `172.30.23.20` through
`127.0.0.11`. A second container's explicit DNS override delivered the query
for `override.test` to a local UDP peer, which deliberately withheld its
answer; the lookup was bounded at three seconds. The fixture made no public
DNS request.

The signed host binary had SHA-256
`0894a1afce9b415722c95b2d57323ad1a09bcaa3818145f314ae0d1f54620352`.
The candidate ARM64 `ctrs-init` had SHA-256
`6c822ba70adb4869e7991c7bf14325f1969a5a0b17aea7f66e90fd8d3e987742`.
Its initramfs had SHA-256
`20cef6908605b8ae8437124d81b067ed1f7e08cd5215571fe291bc94717ba0df`.
To repeat it, set `BIN` to the signed candidate host, `GUEST_DIR` to a
directory with the candidate `initramfs.cpio`, a matching `Image` and
`data.img`, `ROOTFS` to an ARM64 BusyBox root filesystem tar, and `WORK` to a
nonexistent scratch directory. The private daemon used a clone of the
installed data disk and shut down after the check. The fixture does not
qualify a production DNS switch or release.
