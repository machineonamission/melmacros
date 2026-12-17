# syntax=docker/dockerfile:1
FROM docker.io/library/rust:1-slim AS build
WORKDIR /app

# All deps are rustls-based and libsqlite3-sys bundles its C sources, so
# rust:slim's toolchain is enough — no openssl/pkg-config gymnastics needed.
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

FROM docker.io/library/debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /app/target/release/melmacros /usr/local/bin/melmacros

# The bot reads ./config.toml from its working directory; point its
# database_url at /app/data/melmacros.db and mount both here
# (see the quadlet unit on the server).
WORKDIR /app
CMD ["melmacros"]
