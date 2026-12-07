# Reproducible Linux environment for OhSnap!
#
#   docker build --target dev -t ohsnap-dev .
#   docker run --rm -it --device /dev/fuse --cap-add SYS_ADMIN \
#       --security-opt apparmor:unconfined ohsnap-dev            # runs ALL tests
#   docker run --rm -it --device /dev/fuse --cap-add SYS_ADMIN \
#       --security-opt apparmor:unconfined ohsnap-dev bash       # play around
#
# The `runtime` stage is a small image with just the binary:
#   docker build -t ohsnap .
#   docker run --rm -it --device /dev/fuse --cap-add SYS_ADMIN ohsnap --help

FROM rust:1-bookworm AS dev
RUN apt-get update \
 && apt-get install -y --no-install-recommends fuse3 \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# Build dependencies first so they are cached between code changes.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src benches && echo "fn main(){}" > src/main.rs && touch src/lib.rs \
 && echo "fn main(){}" > benches/throughput.rs \
 && cargo build --release --locked && rm -rf src benches
COPY . .
RUN touch src/lib.rs src/main.rs \
 && cargo build --release --locked \
 && cargo test --locked --no-run \
 && cp target/release/ohsnap /usr/local/bin/ohsnap
ENV OHSNAP_FUSE_TESTS=1
CMD ["bash", "-c", "cargo test --locked && bash scripts/demo.sh && bash scripts/fuse_demo.sh"]

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends fuse3 ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=dev /usr/local/bin/ohsnap /usr/local/bin/ohsnap
ENTRYPOINT ["ohsnap"]
