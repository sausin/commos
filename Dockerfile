# syntax=docker/dockerfile:1
# CommOS on Alpine: one static binary, a user without privileges, and a small script for the first start.
#
#   docker build -t commos .
#   docker run -d --name commos --network host -v commos:/var/lib/commos commos
#   docker logs commos        # says where the dashboard is, and its password
#
# Releases are not compiled here: they put in the binaries that were already built and signed, with
# `--build-context build=<dir>`, where <dir> holds out/<arch>/commosd.

FROM rust:1-alpine AS build
WORKDIR /src
COPY contracts contracts
COPY reference reference
WORKDIR /src/reference
ARG TARGETARCH
# There is no git history in here to take the version from.
ARG COMMOS_VERSION=docker
ENV COMMOS_VERSION=$COMMOS_VERSION
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/reference/target,id=commos-target-$TARGETARCH \
    cargo build --release --locked --bin commosd \
    && install -D target/release/commosd /out/$TARGETARCH/commosd

FROM alpine:3.23
ARG TARGETARCH
LABEL org.opencontainers.image.title="CommOS" \
      org.opencontainers.image.description="A phone system in one binary: SIP, voicemail, conferences, browser calls and a dashboard" \
      org.opencontainers.image.source="https://github.com/sausin/commos"
RUN adduser -S -D -H -u 10001 -h /var/lib/commos commos \
    && install -d -o commos -m 0750 /var/lib/commos
COPY --from=build --chmod=0755 /out/$TARGETARCH/commosd /usr/local/bin/commosd
COPY --chmod=0755 reference/deploy/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
USER commos
WORKDIR /var/lib/commos
VOLUME /var/lib/commos
# For documentation. Audio uses a port per party, chosen as calls come, so use the host's network.
EXPOSE 8080/tcp 8443/tcp 5060/udp 5061/tcp
# Calls in progress get time to end their signalling.
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
    CMD wget -q -O /dev/null "http://127.0.0.1:${COMMOS_HTTP_PORT:-8080}/livez" || exit 1
ENTRYPOINT ["docker-entrypoint.sh"]
