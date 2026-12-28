# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY docs/integrations.md docs/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/ao /ao

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --create-home ao \
 && git config --system --add safe.directory '*' \
 && mkdir -p /data /config && chown ao /data
COPY --from=build /ao /usr/local/bin/ao
ENV AO_DATA_DIR=/data \
    AO_CONFIG=/config/ao.toml \
    AO_BIND=0.0.0.0:8787 \
    AO_RETRIEVE_HINT=http \
    AO_IN_CONTAINER=1
USER ao
VOLUME ["/data"]
EXPOSE 8787
HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 CMD ["ao", "health"]
ENTRYPOINT ["ao"]
CMD ["proxy"]
