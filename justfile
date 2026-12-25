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
