# syntax=docker/dockerfile:1
# SPDX-License-Identifier: Apache-2.0
#
# The hosted ibridge server. Build: docker build -t ibridge:src .
# Run:   docker run --rm -p 8080:8080 -v ibridge-data:/data ibridge:src \
#          serve --hosted --http 0.0.0.0:8080 --public-url https://ibridge.example --data-dir /data
# See docs/self-host.md.

ARG RUST_VERSION=1.100.0

FROM rust:${RUST_VERSION}-bookworm AS chef
RUN cargo install --locked cargo-chef@0.1.78
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked --features hosted -p ibridge --recipe-path recipe.json
COPY . .
RUN cargo build --release --locked --features hosted -p ibridge \
    && mkdir /data-seed

# The debug variant adds a busybox shell, so `docker exec` works and `ibridge admin`
# can be run on the host. (Render's SSH does not: see docs/deploy-render.md.) Pinned by the digest of its multi-arch
# index (amd64 and arm64), so a rebuild never picks up a different base. To update:
# `docker buildx imagetools inspect gcr.io/distroless/cc-debian12:debug-nonroot`,
# copy the top-level Digest here, and rebuild.
FROM gcr.io/distroless/cc-debian12:debug-nonroot@sha256:923320b891f20d5f4bd43ed3a72eeee2f3323d481d6f4bd8d0b2c96d1c0758bc
COPY --from=builder /src/target/release/ibridge /usr/local/bin/ibridge
# 65532 is the image's nonroot user. The volume starts out owned by it.
COPY --from=builder --chown=65532:65532 /data-seed /data
USER nonroot
# No VOLUME line: Railway refuses Dockerfiles that declare one ("docker VOLUME
# ... is not supported, use Railway Volumes"). Mount a volume at /data instead.
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/ibridge"]
CMD ["--help"]
