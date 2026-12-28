# syntax=docker/dockerfile:1
#
# NERO 0.1.0 container image.
#
# Build from the repository root (the build context needs Cargo.toml,
# Cargo.lock, and src/):
#
#   docker build -f deploy/Dockerfile -t nero:0.1.0 .
#
# Run with the configuration and document root bind-mounted read-only. The
# paths inside nero.toml are paths in the container, so use /var/www/site:
#
#   docker run --rm --name nero \
#     -p 127.0.0.1:8080:8080 \
#     -v "$PWD/nero.toml:/etc/nero/nero.toml:ro" \
#     -v "$PWD/site:/var/www/site:ro" \
#     -v "$PWD/certs:/etc/nero/certs:ro" \
#     nero:0.1.0
#
# The image runs as the unprivileged user nero (UID/GID 10001). Bind-mounted
# files must be readable by that UID; private keys should be mode 0600 and
# owned by 10001 on the host (or mounted with the right ownership). The built-in
# config example uses high ports; to bind 80/443 in the container, use high
# ports and publish them (for example -p 80:8080) or add CAP_NET_BIND_SERVICE to
# the container and configure those ports.
#
# NERO has no configuration reload in 0.1.0: recreate/restart the container to
# apply a new configuration. Logs go to stdout (docker logs).
#
# The admin listener defaults to 127.0.0.1:9090, which is not reachable from
# outside the container. Either keep it that way (use `docker exec` with a
# static client, or scrape it from a sidecar in the same network namespace), or
# bind it to 0.0.0.0 in nero.toml and reach it over an internal Docker network
# without publishing the port.

# --- Build stage -----------------------------------------------------------
# Pinned to the MSRV declared in Cargo.toml (rust-version = "1.85").
FROM rust:1.85-bookworm AS build

WORKDIR /build

# Fetch dependencies first so this layer is cached when only src/ changes.
COPY Cargo.toml Cargo.lock ./
RUN cargo fetch --locked

COPY src ./src
RUN cargo build --release --locked --bin nero

# --- Runtime stage ---------------------------------------------------------
FROM debian:bookworm-slim AS runtime

# ca-certificates keeps outbound TLS possible for future upstream-TLS support
# and for ordinary tooling; NERO itself does not make outbound requests in
# 0.1.0 beyond plain-HTTP reverse proxying.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 nero \
    && useradd --system --uid 10001 --gid nero --home-dir /nonexistent --shell /usr/sbin/nologin nero \
    && install -d -m 755 -o root -g root /etc/nero /var/www

COPY --from=build /build/target/release/nero /usr/local/bin/nero

USER nero:nero
# Data ports only. The admin listener is loopback-only by default and is not
# exposed by the image; see the note above.
EXPOSE 8080 8443

ENTRYPOINT ["/usr/local/bin/nero"]
CMD ["run", "-c", "/etc/nero/nero.toml"]
