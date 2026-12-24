# The canonical musl toolchain image carries the pinned nightly with clippy, rust-src and
# the x86_64-unknown-linux-musl and aarch64-unknown-linux-musl targets, the owned clang as
# the C compiler and linker for both, musl-dev, binutils, xz, the busybox bzip2 and the CA
# bundle. zstd is the remaining archive tool the tests drive.
FROM ghcr.io/joshuarli/musl-toolchain@sha256:701a7cf586e604f6aa45f157f1c4686659dff39124ccba0b5de92f9dbc9f648a
ADD --checksum=sha256:720a05ea4b6dbac75d19bb8fd9540e5083a429f0023aeb2bb08f19f97a1eb8dd https://mirror.17166969.xyz/current/alpine/keys/stuff-078fd572.rsa.pub /etc/apk/keys/stuff-078fd572.rsa.pub
COPY --from=oci.17166969.xyz/owned-tools@sha256:eec462469e1c37ed397ef3aab7a8e4fbcff940729e31b948ff7efdcc89118ba2 /opt/laputa /opt/laputa
ENV PATH=$PATH:/opt/laputa/bin

RUN apk add --no-cache --repository=https://mirror.17166969.xyz/current/alpine/v3.24/main --repository=https://mirror.17166969.xyz/current/alpine/v3.24/community zstd=1.6.0-r1
