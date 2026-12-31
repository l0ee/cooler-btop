FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web

RUN cargo build --release --locked --bin cooler-btop

FROM debian:bookworm-slim

RUN addgroup --system cooler-btop \
    && adduser --system --ingroup cooler-btop --no-create-home cooler-btop

COPY --from=builder /src/target/release/cooler-btop /usr/local/bin/cooler-btop

USER cooler-btop

EXPOSE 8080

# The daemon requires an explicit credential for the container's non-loopback
# bind. Pass it at runtime with -e rather than baking a secret into the image.
CMD ["sh", "-c", "test -n \"${COOLER_BTOP_AUTH_TOKEN:?COOLER_BTOP_AUTH_TOKEN must be set}\" && exec /usr/local/bin/cooler-btop --daemon --host 0.0.0.0 --port 8080"]
