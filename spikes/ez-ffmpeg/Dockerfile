# Spike: one static musl executable with FFmpeg linked in, through ez-ffmpeg.
#
# Stage 1 builds the C stack ONE time into /opt/static, so every library has
# one copy. Stage 2 builds the Rust binary against it. Stage 3 is FROM scratch.

FROM alpine:3.24 AS cstack
RUN apk add --no-cache build-base pkgconf nasm git bash autoconf automake libtool linux-headers meson ninja \
        zlib-dev zlib-static libwebp-dev libwebp-static
ENV PREFIX=/opt/static \
    PKG_CONFIG_PATH=/opt/static/lib/pkgconfig

# x264 (GPL). Alpine has no static package, so build it.
RUN git clone --depth 1 --branch stable https://code.videolan.org/videolan/x264.git /src/x264 \
 && cd /src/x264 && git log -1 --format='x264 %H' \
 && ./configure --prefix=$PREFIX --enable-static --disable-cli --enable-pic \
 && make -j"$(nproc)" && make install

# zimg, needed by the zscale filter (core's HDR tonemap chain).
RUN git clone --depth 1 --branch release-3.0.6 https://github.com/sekrit-twc/zimg.git /src/zimg \
 && cd /src/zimg && ./autogen.sh \
 && ./configure --prefix=$PREFIX --enable-static --disable-shared --with-pic \
 && make -j"$(nproc)" && make install

# dav1d: software AV1 decoding (FFmpeg's own AV1 decoder needs hardware).
RUN git clone --depth 1 --branch 1.5.3 https://code.videolan.org/videolan/dav1d.git /src/dav1d \
 && cd /src/dav1d && meson setup build --prefix=$PREFIX --libdir=lib --buildtype=release \
        --default-library=static -Denable_tools=false -Denable_tests=false \
 && ninja -C build install

# FFmpeg 8.1.4, static, no autodetect (nothing is picked up by chance),
# no network (the service downloads with its own HTTP client).
RUN git clone --depth 1 --branch n8.1.4 https://github.com/FFmpeg/FFmpeg.git /src/ffmpeg \
 && cd /src/ffmpeg \
 && ./configure --prefix=$PREFIX --pkg-config-flags=--static \
        --enable-static --disable-shared --enable-pic \
        --disable-autodetect --enable-pthreads --enable-zlib \
        --enable-gpl --enable-libx264 --enable-libwebp --enable-libzimg --enable-libdav1d \
        --disable-network --disable-doc --disable-debug --disable-ffplay \
        --extra-libs='-lstdc++' \
 && make -j"$(nproc)" && make install \
 && grep -E '^EXTRALIBS' ffbuild/config.mak

# Stage 2: the Rust tool chain (Alpine's rust builds host tools dynamic,
# so bindgen can load libclang; the target binary is static by RUSTFLAGS).
FROM cstack AS rustenv
RUN apk add --no-cache rust cargo clang22-dev
ENV PKG_CONFIG_ALL_STATIC=1 \
    RUSTFLAGS="-C target-feature=+crt-static"

FROM rustenv AS rust
WORKDIR /w
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/root/.cargo/registry \
    --mount=type=cache,target=/w/target \
    cargo build --release --target x86_64-alpine-linux-musl \
 && cp target/x86_64-alpine-linux-musl/release/ezff-spike /ezff-spike \
 && (ldd /ezff-spike || true) && ls -la /ezff-spike

# Stage 3: nothing but the binary.
FROM scratch
COPY --from=rust /ezff-spike /ezff-spike
ENTRYPOINT ["/ezff-spike"]
