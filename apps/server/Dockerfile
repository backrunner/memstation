FROM rust:1.100.0-bookworm AS build
WORKDIR /src
COPY . .
WORKDIR /src/apps/server
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/apps/server/target \
    cargo build --release -p memstation-cli --bin memstation && \
    mkdir -p /out && cp /src/apps/server/target/release/memstation /out/memstation

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libssl3 && rm -rf /var/lib/apt/lists/*
LABEL org.opencontainers.image.source="https://github.com/backrunner/memstation" \
      org.opencontainers.image.licenses="Apache-2.0"
WORKDIR /app
COPY --from=build /out/memstation /usr/local/bin/memstation
COPY --from=build /src/apps/server/migrations ./migrations
COPY LICENSE NOTICE THIRD_PARTY_NOTICES.md /usr/share/licenses/memstation/
EXPOSE 8080
EXPOSE 9090
ENTRYPOINT ["/usr/local/bin/memstation"]
CMD ["serve"]
