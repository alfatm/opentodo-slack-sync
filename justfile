set positional-arguments

[private]
default:
    @just --list

fmt:
    cargo fmt

# The one check: every agent and the release job run it before handing anything on.
check: lint test

lint:
    cargo deny --log-level error check --hide-inclusion-graph
    cargo fmt --check
    cargo sort -c -w
    cargo machete backend/crates
    cargo workspace-lints
    git ls-files -z '*Dockerfile' | xargs -0 -r hadolint
    cargo clippy --workspace --all-targets -- -D warnings

# Plain `cargo test` is not used here. Extra arguments go to nextest as given: `just test -p sync`.
test *args:
    cargo nextest run --workspace --no-tests=pass "$@"

build:
    cargo build --release -p server
