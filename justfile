default:
    @just --list

fmt:
    cargo fmt

build:
    cargo build

clippy:
    cargo clippy --all-targets --all-features

test:
    cargo test

# Run the integration test, which needs a scruple binary
test-it scruple="../scruple/target/release/scruple":
    cargo build --release
    SCRUPLE={{ scruple }} integration_tests/devnet.py
