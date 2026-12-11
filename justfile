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

# The database tests of the store and the server, against a throwaway PostgreSQL 17 on 127.0.0.1:55432, removed afterwards.
test-db:
    #!/usr/bin/env bash
    set -euo pipefail
    name="opentodo-slack-sync-test-db-$$-$RANDOM"
    trap 'docker stop "$name" >/dev/null 2>&1 || true' EXIT
    docker run -d --rm --name "$name" -e POSTGRES_PASSWORD=test -p 127.0.0.1:55432:5432 postgres:17 >/dev/null
    for _ in $(seq 60); do
        if docker exec "$name" pg_isready -U postgres -h 127.0.0.1 -q; then
            ready=1
            break
        fi
        sleep 0.5
    done
    if [ -z "${ready:-}" ]; then
        echo "PostgreSQL did not become ready within 30 s" >&2
        exit 1
    fi
    TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55432/postgres cargo nextest run -p store -p server --run-ignored only

build:
    cargo build --release -p server
