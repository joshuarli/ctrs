FROM alpine:3.20
COPY --from=oci.17166969.xyz/owned-tools@sha256:df23a1a8a44386afea9a5c5325809f2dfb4c6657021a7c8eb839a435354015cb /opt/laputa /opt/laputa
ENV PATH=$PATH:/opt/laputa/bin
RUN apk add --no-cache musl-dev >/dev/null
COPY fixtures/seccomp-probe.c /seccomp-probe.c
RUN clang -static -O2 -Wall -o /seccomp-probe /seccomp-probe.c
