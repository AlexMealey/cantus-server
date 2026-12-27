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

# Debian's ffmpeg package brings 470 MB of video support. This one only reads the
# formats that Cantus accepts and writes Opus. A change in small.rs may need more parts.
FROM debian:trixie-slim AS ffmpeg
RUN sed -i 's/^Types: deb$/Types: deb deb-src/' /etc/apt/sources.list.d/debian.sources \
    && apt-get update \
    && apt-get install -y --no-install-recommends dpkg-dev gcc libc6-dev libopus-dev make nasm pkg-config
WORKDIR /build
RUN apt-get source ffmpeg \
    && cd ffmpeg-*/ \
    && ./configure --disable-everything --disable-autodetect --disable-doc --disable-debug \
        --disable-network --disable-ffplay --disable-ffprobe --disable-avdevice --disable-swscale \
        --enable-libopus --enable-protocol=file \
        --enable-demuxer=flac,mp3,mov --enable-parser=flac,mpegaudio,aac \
        --enable-decoder=flac,mp3float,mp3,aac \
        --enable-encoder=libopus --enable-muxer=ogg \
        --enable-filter=aresample,aformat,anull \
        --pkg-config-flags=--static --extra-ldflags=-static \
    && make -j"$(nproc)" ffmpeg \
    && strip ffmpeg \
    && install -D ffmpeg /out/ffmpeg

FROM debian:trixie-slim AS server
# The certificates are for looking up music online.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --uid 10001 --user-group --no-create-home --shell /usr/sbin/nologin cantus
COPY --from=ffmpeg /out/ffmpeg /usr/local/bin/ffmpeg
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

# The web app, from the folder that `--build-context web-source=` names. Its files
# are the same for every processor.
FROM --platform=$BUILDPLATFORM node:22-trixie-slim AS web
RUN npm install --global corepack@latest && corepack enable
WORKDIR /build
COPY --from=web-source . .
RUN pnpm install --frozen-lockfile && pnpm build

# With `--target full`: the server and the web app in one image.
FROM server AS full
COPY --from=web /build/build /web
ENV CANTUS_WEB_DIR=/web

# Without it: only the server.
FROM server
