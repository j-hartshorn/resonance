set default-list := true
set positional-arguments

# Build the debug binary.
build:
    cargo build

# Run the application with optional arguments.
run *args:
    cargo run -- "$@"

# Format Rust sources.
fmt:
    cargo fmt

# Check Rust source formatting without changing files.
fmt-check:
    cargo fmt --check

# Lint all targets and features with warnings denied.
lint:
    cargo clippy --all-targets --all-features -- -D warnings

# Run tests with optional filter arguments.
test *args:
    cargo test "$@"

# Run the serial release direct-link process test.
test-direct:
    cargo test --release --test direct_link_e2e -- --test-threads=1

# Run the native formatting, lint, test, and feature gate.
verify: fmt-check lint test test-direct
    cargo tree -e features -i str0m

# Run the isolated-host Docker topology test.
verify-topology:
    cargo test --release --test isolated_direct_link_e2e -- --ignored --test-threads=1

# Run the native and isolated-host verification gates.
verify-all: verify verify-topology
