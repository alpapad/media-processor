# media-processor (PoC). Ubuntu 24.04, as the core backend: the same ffmpeg 6.1, libvips 8.15 and ImageMagick 6.
# No crates: the build needs only Rust, a C compiler, pkg-config and the -dev packages of the media libraries.

FROM ubuntu:noble AS build
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates curl build-essential pkg-config \
      libavformat-dev libavcodec-dev libavutil-dev \
      libvips-dev libmagickwand-6.q16-dev \
    && rm -rf /var/lib/apt/lists/*
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
ENV PATH=/root/.cargo/bin:$PATH
WORKDIR /src
COPY Cargo.toml build.rs ./
COPY src ./src
RUN cargo test --release --offline && cargo build --release --offline

FROM ubuntu:noble
# The runtime libraries only (no ffmpeg, vips or convert tools). HEIC through libvips needs the libde265 plugin.
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      libavformat60 libavcodec60 libavutil58 \
      libvips42t64 libmagickwand-6.q16-7t64 libmagickcore-6.q16-7-extra \
      libheif1 libheif-plugin-libde265 ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --create-home media
COPY --from=build /src/target/release/media-processor /usr/local/bin/
USER media
ENV MMP_LISTEN=0.0.0.0:8086
EXPOSE 8086
ENTRYPOINT ["/usr/local/bin/media-processor"]
