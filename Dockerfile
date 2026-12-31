# ---- сборка ----
FROM rust:slim AS build
WORKDIR /app
# native-tls (openssl-sys) требует libssl-dev + pkg-config; в rust:slim их нет
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
COPY . .
RUN cargo build --release

# ---- рантайм ----
FROM debian:stable-slim
# iputils-ping: ICMP liveness probing. The container runs as root on the host
# network, so raw ICMP works.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl iputils-ping \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /app/target/release/clonesvc /usr/local/bin/clonesvc
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://localhost:3000/health || exit 1
CMD ["clonesvc"]