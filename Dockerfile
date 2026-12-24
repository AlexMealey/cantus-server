# syntax=docker/dockerfile:1
FROM rust:1-slim-trixie AS build
WORKDIR /build
COPY . .
# The cache mounts keep compiled dependencies between builds on the same machine.
# They are not part of the image, so the binary is copied out in the same step.
# Cargo compares timestamps, so `touch` stops it from reusing an outdated binary.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    find src migrations build.rs -exec touch {} + \
    && cargo build --release --locked --bin cantus-server \
    && install -D target/release/cantus-server /out/cantus-server \
    && mkdir /out/data

FROM debian:trixie-slim
# The certificates are for looking up music online.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --uid 10001 --user-group --no-create-home --shell /usr/sbin/nologin cantus
COPY --from=build /out/cantus-server /usr/local/bin/cantus-server
# A new named volume mounted here inherits this ownership.
COPY --from=build --chown=cantus:cantus /out/data /data
ENV CANTUS_LISTEN=0.0.0.0:8080 CANTUS_DATA_DIR=/data
USER cantus
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --start-interval=1s \
    CMD ["cantus-server", "healthcheck"]
ENTRYPOINT ["cantus-server"]
