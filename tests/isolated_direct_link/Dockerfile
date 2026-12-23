FROM rust:1.92-bookworm AS builder

WORKDIR /build
RUN apt-get update \
    && apt-get install --yes --no-install-recommends cmake git libasound2-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
COPY . .
RUN cargo build --release --locked

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install --yes --no-install-recommends \
        conntrack coturn iproute2 iptables libasound2 procps socat \
    && rm -rf /var/lib/apt/lists/*
COPY tests/isolated_direct_link/homes.sh /usr/local/bin/homes.sh
COPY --from=builder /build/target/release/resonance /usr/local/bin/resonance
ENTRYPOINT ["/usr/local/bin/resonance"]
