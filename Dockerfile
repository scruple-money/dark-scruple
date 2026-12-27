# The Rust version is NOT pinned by this tag — it comes from
# rust-toolchain.toml, which rustup in this image reads. The tag only
# bootstraps rustup, so it deliberately floats on the latest 1.x.
#
# The scruple sources are a separate build context:
#   docker build --build-context scruple=../scruple .
FROM rust:1-slim-bookworm AS builder
# Needed for RandomX
RUN apt-get update \
    && apt-get install --yes --no-install-recommends cmake g++ git make \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace

# Install the pinned toolchain before copying the source, so the download
# is cached in its own layer and is not invalidated by code changes.
COPY rust-toolchain.toml .
RUN rustup toolchain install

COPY --from=scruple . /scruple
COPY . .

RUN cargo build --locked --release -p dark_scruple_node -p dark_scruple_cli

# Runtime stage
FROM debian:bookworm-slim

# Run as a non-root user so a compromised container cannot write host-mapped
# paths as root, and so wallet / cookie files created at runtime are not owned
# by uid 0.
RUN groupadd --system --gid 1000 dark_scruple \
    && useradd --system --uid 1000 --gid dark_scruple --home-dir /var/lib/dark_scruple \
       --shell /usr/sbin/nologin dark_scruple \
    && mkdir -p /var/lib/dark_scruple \
    && chown -R dark_scruple:dark_scruple /var/lib/dark_scruple

COPY --from=builder /workspace/target/release/dark_scruple /bin/dark_scruple
COPY --from=builder /workspace/target/release/dark_scruple_cli /bin/dark_scruple_cli

# Verify we placed the binary in the right place,
# and that it's executable.
RUN dark_scruple --help

USER dark_scruple
WORKDIR /var/lib/dark_scruple
ENV HOME=/var/lib/dark_scruple

ENTRYPOINT ["dark_scruple"]
