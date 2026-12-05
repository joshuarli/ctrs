FROM alpine:3.20
COPY --from=oci.17166969.xyz/owned-tools@sha256:17b15658eaa48a259182d74f7b3cef5269a3f706f88a29ac07ce511db32ede1e /opt/laputa /opt/laputa
ENV PATH=$PATH:/opt/laputa/bin
RUN apk add --no-cache musl-dev >/dev/null
COPY fixtures/seccomp-probe.c /seccomp-probe.c
RUN clang -static -O2 -Wall -o /seccomp-probe /seccomp-probe.c
