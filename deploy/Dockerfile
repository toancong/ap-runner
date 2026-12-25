# syntax=docker/dockerfile:1
ARG RUST_IMAGE=docker.io/library/rust:1.100.1-trixie
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot

FROM ${RUST_IMAGE} AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml README.md ./
COPY src/ ./src/
COPY deploy/managed_setup.py ./deploy/managed_setup.py
RUN rustc --version | grep -Eq '^rustc 1\.100\.1[[:space:]]' \
    && cargo build --release --locked --bin ap-runner \
    && install -D -m 0755 target/release/ap-runner /out/ap-runner \
    && install -d -m 0700 /out/data/state \
    && install -m 0600 /dev/null /out/data/state/.runner-state

FROM ${RUNTIME_IMAGE} AS runtime
COPY --from=build /out/ap-runner /usr/local/bin/ap-runner
COPY --from=build --chown=65532:65532 /out/data/ /var/lib/runner/
USER 65532:65532
WORKDIR /var/lib/runner/state
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/ap-runner"]
CMD ["--help"]
