# Сборка
FROM rust:slim AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

# Рантайм
FROM debian:slim
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /app/target/release/clonesvc /usr/local/bin/clonesvc
EXPOSE 3000
CMD ["clonesvc"]