FROM rust:1.93-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY rjs-bot/Cargo.toml ./rjs-bot/Cargo.toml
COPY rjs-bot/src ./rjs-bot/src
RUN cargo build --release --locked -p rjs-bot

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates ffmpeg \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --create-home bot
COPY --from=builder /build/target/release/rjs-bot /usr/local/bin/rjs-bot
WORKDIR /home/bot
USER bot
ENV PORT=10000
EXPOSE 10000
CMD ["/usr/local/bin/rjs-bot"]
