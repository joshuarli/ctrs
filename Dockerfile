FROM rust:1.100.0-alpine@sha256:de1e0058543a81ed7b046629167db587c67a94bdf37cce14eb27f0ec83baaffb
COPY --from=oci.17166969.xyz/owned-tools@sha256:17b15658eaa48a259182d74f7b3cef5269a3f706f88a29ac07ce511db32ede1e /opt/laputa /opt/laputa
ENV PATH=$PATH:/opt/laputa/bin

# config.toml selects rust-lld for aarch64-unknown-linux-musl, which cannot find this image's musl CRT objects; cc links against musl-dev instead.
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=cc

RUN apk add --no-cache musl-dev binutils ca-certificates bzip2 xz zstd \
    && rustup component add clippy
