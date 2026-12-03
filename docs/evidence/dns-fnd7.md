# Hickory DNS integration

The guest server and host relay use `ctrs-dns` to decode questions with
`hickory-proto` from owned revision `bd37cafbdd86112a6da32878f8c9bab22e14377e`.
They retain the original question bytes for forwarding and replies. The relay
continues to select host and VPN resolvers from the system configuration.
Hickory's default features are disabled and the `std` feature is enabled.

The guest DNS tests passed 13 cases on native ARM64 Linux musl. The host relay
passed four tests on native macOS ARM64. On x86-64 Linux musl, the guest and
host passed the same 13 and four cases in a network-isolated container. The
tests cover malformed and
compressed questions, local name lookup, UDP forwarding, response matching,
per-client limits, host resolver routing and failure replies. The forwarding
test checks that an unknown query type and EDNS bytes reach the peer unchanged.

The ARM64 Linux test executable had SHA-256
`9208a63547e821fa1cc7feed61af82513e831ae8fcbca7a3ac43a8e9a972f30c`.
It was cross-built with the November 9 nightly and executed in a native ARM64
VM with one CPU and 1 GiB. The host tests used the September 15 nightly.

On macOS ARM64, `tests/qualification/dns_darwin.sh` ran a private daemon and
guest with one CPU and 1 GiB. It resolved a container name and alias to the
expected address. A second container's explicit DNS override delivered a query
to a local UDP peer, which deliberately withheld its answer. The lookup was
bounded at three seconds. The fixture made no public DNS request.
To repeat it, set `BIN` to the signed candidate host, `GUEST_DIR` to the
candidate initramfs and matching kernel and disk assets, `ROOTFS` to an ARM64
BusyBox root filesystem tar, and `WORK` to a nonexistent scratch directory.

The signed host binary had SHA-256
`d3e8df3ef73918057c72977ecdb6259329bbb0f9fbab2e8e8e7f83d5bd2edb52`.
The candidate ARM guest `ctrs-init` had SHA-256
`a8b2a56f094e8a29c954d3ba46dd9b68a7dd0a48715f005a85c4b5ab8f7bc3d3`.
Its initramfs had SHA-256
`630188756e4c62ec9b52da13009d44e43206672b18ec7bfa2d7930222bde283c`.
The private daemon used a clone of the installed data disk and shut down after
the check. The fixture does not qualify a production DNS switch or release.
