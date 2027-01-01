check: fmt lint build test

fmt:
    cargo fmt --all -- --check

lint:
    cargo clippy --locked --all-targets -- -D warnings

build:
    cargo build --locked

test:
    cargo test --locked
