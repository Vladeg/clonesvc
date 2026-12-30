# ---- сборка ----
FROM rust:slim AS build
WORKDIR /app
COPY . .
RUN cargo build --release

# ---- рантайм ----
FROM debian:slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /app/target/release/clonesvc /usr/local/bin/clonesvc
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://localhost:3000/health || exit 1
CMD ["clonesvc"]