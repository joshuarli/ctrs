FROM alpine:3.23@sha256:469c9ea410b9215eaee7976ba6c0639039b444be8e5d638f7abbada189971eb2
ARG DEVBOX_PACKAGES=
RUN apk add --no-cache docker docker-cli-buildx e2fsprogs git python3 rsync $DEVBOX_PACKAGES
COPY init.sh /usr/local/sbin/devbox-init
WORKDIR /work
STOPSIGNAL SIGTERM
ENTRYPOINT ["/sbin/tini-static", "--", "/usr/local/sbin/devbox-init"]
