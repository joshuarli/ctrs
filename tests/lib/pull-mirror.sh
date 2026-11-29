#!/bin/sh
set -eu

case ${1:-} in
  start)
    : "${CTRS_TEST_MIRROR_PORT:?set CTRS_TEST_MIRROR_PORT}"
    : "${CTRS_TEST_MIRROR_CACHE:?set CTRS_TEST_MIRROR_CACHE}"
    mkdir -p "$CTRS_TEST_MIRROR_CACHE"
    docker run -d --name ctrs-test-mirror -p "127.0.0.1:$CTRS_TEST_MIRROR_PORT:5000" \
      -v "$CTRS_TEST_MIRROR_CACHE:/var/lib/registry" \
      -e REGISTRY_PROXY_REMOTEURL=https://registry-1.docker.io \
      public.ecr.aws/docker/library/registry:2
    ;;
  stop) docker rm -f ctrs-test-mirror ;;
  *) printf 'usage: pull-mirror.sh start|stop\n' >&2; exit 2 ;;
esac
