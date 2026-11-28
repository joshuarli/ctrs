FROM public.ecr.aws/docker/library/node:22-alpine
RUN apk add --no-cache docker-cli docker-cli-buildx git \
    && npm install -g @devcontainers/cli@0.91.0 \
    && devcontainer --version
