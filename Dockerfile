# Build
FROM rust:1-slim-bookworm AS build

# lz4 and the TLS stack in the dependency tree need a C toolchain.
RUN apt-get update && apt-get install -y --no-install-recommends \
        pkg-config libssl-dev ca-certificates clang \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Copy the manifests first so the dependency layer caches independently of the
# source. The dummy sources give cargo something to compile against.
COPY Cargo.toml Cargo.lock ./
COPY crates/rssa-core/Cargo.toml       crates/rssa-core/
COPY crates/rssa-store/Cargo.toml      crates/rssa-store/
COPY crates/rssa-plugins/Cargo.toml    crates/rssa-plugins/
COPY crates/rssa-server/Cargo.toml     crates/rssa-server/
COPY crates/rssa-client/Cargo.toml     crates/rssa-client/
COPY crates/rssa/Cargo.toml            crates/rssa/
RUN for c in rssa-core rssa-store rssa-plugins rssa-server rssa-client; do \
        mkdir -p crates/$c/src && echo '' > crates/$c/src/lib.rs; \
    done \
 && mkdir -p crates/rssa/src && echo 'fn main() {}' > crates/rssa/src/main.rs \
 && cargo build --release --locked -p rssa \
 && rm -rf crates/*/src

COPY . .
# Touch so cargo rebuilds the real sources rather than trusting the stubs.
RUN find crates -name '*.rs' -exec touch {} + \
 && cargo build --release --locked -p rssa \
 && strip target/release/rssa

# Run
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --home-dir /var/lib/rssa --shell /usr/sbin/nologin rssa

COPY --from=build /src/target/release/rssa /usr/local/bin/rssa

# The config and data directories the daemon expects. Mount a volume over
# /var/lib/rssa to keep the database across container restarts.
RUN mkdir -p /etc/rssa /var/lib/rssa && chown -R rssa:rssa /etc/rssa /var/lib/rssa

USER rssa
WORKDIR /var/lib/rssa
VOLUME ["/var/lib/rssa", "/etc/rssa"]

# Bind every interface inside the container; publish it with -p.
#
# rssa refuses a non-loopback listener without a token, so you MUST also pass
# one. That is deliberate: the API can create and delete feeds, and a container
# that silently exposed it unauthenticated would be worse than one that will not
# start. The error names the fix.
#
#   docker run -d --name rssa -p 8787:8787 \
#     -e RSSA_SERVER__TOKEN=$(openssl rand -hex 24) \
#     -v rssa-data:/var/lib/rssa \
#     ghcr.io/rangertaha/rssa
#
ENV RSSA_SERVER__LISTEN=0.0.0.0:8787
EXPOSE 8787

# `health` hits the unauthenticated /healthz, so the check needs no token.
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/usr/local/bin/rssa", "--server", "http://127.0.0.1:8787", "health"]

ENTRYPOINT ["/usr/local/bin/rssa"]
CMD ["server"]
