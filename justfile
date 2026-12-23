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

# Test mining through a pool, which needs a scruple-pool binary too
test-pool scruple="../scruple/target/release/scruple" pool="../scruple_pool/target/release/scruple-pool":
    cargo build --release
    SCRUPLE={{ scruple }} SCRUPLE_POOL={{ pool }} integration_tests/devnet.py pool
