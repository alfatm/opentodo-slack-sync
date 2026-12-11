FROM rust:1.100.1-slim-trixie AS builder

# aws-lc, the TLS backend of rustls, builds from C. Unpinned: the base image's suite fixes the versions,
# and a pin breaks on each point release.
# hadolint ignore=DL3008
RUN apt-get update && apt-get install -y --no-install-recommends build-essential cmake \
	&& apt-get clean && rm -rf /var/lib/apt/lists/*

WORKDIR /src
# rust-toolchain.toml names the compiler; rustup fetches it once, ahead of the sources.
COPY rust-toolchain.toml ./
RUN rustup show active-toolchain || rustup toolchain install
COPY . .
RUN --mount=type=cache,id=opentodo-slack-sync-target,target=/src/target \
	--mount=type=cache,id=opentodo-slack-sync-cargo,target=/usr/local/cargo/registry \
	cargo build --release --locked -p server \
	&& cp target/release/opentodo-slack-sync /usr/local/bin/opentodo-slack-sync

FROM debian:13-slim

# The certificates Slack's and OpenTodo's TLS are checked against.
# hadolint ignore=DL3008
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
	&& apt-get clean && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/local/bin/opentodo-slack-sync /usr/local/bin/opentodo-slack-sync

EXPOSE 8080
# By uid: a runtime that cannot read the image's /etc/passwd still runs it unprivileged.
USER 10001

ENTRYPOINT ["/usr/local/bin/opentodo-slack-sync"]
CMD ["run"]
