# media-processor: ONE static musl executable, in a FROM scratch image.
#
# Stage "cstack" builds every C library ONE time into /opt/static, so FFmpeg,
# libvips and ImageMagick share one copy of each (no duplicate symbols, no two
# versions). Alpine -static packages are used where they exist.

FROM alpine:3.24 AS cstack
RUN apk add --no-cache build-base pkgconf nasm git bash autoconf automake libtool linux-headers \
        meson ninja cmake python3 \
        zlib-dev zlib-static libwebp-dev libwebp-static libpng-dev libpng-static \
        libjpeg-turbo-dev libjpeg-turbo-static lcms2-dev lcms2-static libde265-dev libde265-static \
        glib-dev glib-static gettext-dev gettext-static util-linux-dev util-linux-static \
        pcre2-dev pcre2-static expat-dev expat-static libeconf-dev libeconf-static \
 # Alpine's mount.pc does not list libeconf, which the static libmount needs (glib's gio uses libmount).
 && sed -i 's/^Libs.private:.*/Libs.private: -leconf/' /usr/lib/pkgconfig/mount.pc
ENV PREFIX=/opt/static \
    PKG_CONFIG_PATH=/opt/static/lib/pkgconfig \
    PKG_CONFIG="pkg-config --static"

# ---- video ----
RUN git clone --depth 1 --branch stable https://code.videolan.org/videolan/x264.git /src/x264 \
 && cd /src/x264 && ./configure --prefix=$PREFIX --enable-static --disable-cli --enable-pic \
 && make -j"$(nproc)" && make install
RUN git clone --depth 1 --branch release-3.0.6 https://github.com/sekrit-twc/zimg.git /src/zimg \
 && cd /src/zimg && ./autogen.sh \
 && ./configure --prefix=$PREFIX --enable-static --disable-shared --with-pic \
 && make -j"$(nproc)" && make install
RUN git clone --depth 1 --branch 1.5.3 https://code.videolan.org/videolan/dav1d.git /src/dav1d \
 && cd /src/dav1d && meson setup build --prefix=$PREFIX --libdir=lib --buildtype=release \
        --default-library=static -Denable_tools=false -Denable_tests=false \
 && ninja -C build install
RUN git clone --depth 1 --branch n8.1.4 https://github.com/FFmpeg/FFmpeg.git /src/ffmpeg \
 && cd /src/ffmpeg \
 && ./configure --prefix=$PREFIX --pkg-config-flags=--static \
        --enable-static --disable-shared --enable-pic \
        --disable-autodetect --enable-pthreads --enable-zlib \
        --enable-gpl --enable-libx264 --enable-libwebp --enable-libzimg --enable-libdav1d \
        --disable-network --disable-doc --disable-debug --disable-ffplay \
        --extra-libs='-lstdc++' \
 && make -j"$(nproc)" && make install

# ---- images ----
# libffi: glib's gobject needs it, and Alpine has no static package.
RUN git clone --depth 1 --branch v3.8.2 https://github.com/libffi/libffi.git /src/libffi \
 && cd /src/libffi && ./autogen.sh \
 && ./configure --prefix=$PREFIX --libdir=$PREFIX/lib --enable-static --disable-shared --with-pic --disable-docs \
 && make -j"$(nproc)" && make install
RUN git clone --depth 1 --branch v0.6.26 https://github.com/libexif/libexif.git /src/libexif \
 && cd /src/libexif && autoreconf -fi \
 && ./configure --prefix=$PREFIX --enable-static --disable-shared --with-pic --disable-docs --disable-nls \
 && make -j"$(nproc)" && make install
# libheif: HEIC (libde265) and AVIF (dav1d, the same copy FFmpeg uses). Decoders only, no plugins.
RUN git clone --depth 1 --branch v1.23.7 https://github.com/strukturag/libheif.git /src/libheif \
 && cmake -S /src/libheif -B /src/libheif/build -G Ninja -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX=$PREFIX -DCMAKE_INSTALL_LIBDIR=lib -DCMAKE_PREFIX_PATH=$PREFIX \
        -DBUILD_SHARED_LIBS=OFF -DENABLE_PLUGIN_LOADING=OFF -DBUILD_TESTING=OFF -DWITH_EXAMPLES=OFF \
        -DWITH_GDK_PIXBUF=OFF -DWITH_LIBDE265=ON -DWITH_DAV1D=ON \
        -DWITH_X265=OFF -DWITH_AOM_DECODER=OFF -DWITH_AOM_ENCODER=OFF -DWITH_SvtEnc=OFF \
        -DWITH_RAV1E=OFF -DWITH_KVAZAAR=OFF -DWITH_OpenH264_DECODER=OFF -DWITH_FFMPEG_DECODER=OFF \
        -DWITH_JPEG_DECODER=OFF -DWITH_JPEG_ENCODER=OFF -DWITH_OpenJPEG_DECODER=OFF \
        -DWITH_OpenJPEG_ENCODER=OFF -DWITH_UNCOMPRESSED_CODEC=OFF -DWITH_LIBSHARPYUV=OFF \
 && ninja -C /src/libheif/build install
# libvips: static, NO modules (by default heif and others are .so modules loaded at runtime).
RUN git clone --depth 1 --branch v8.18.2 https://github.com/libvips/libvips.git /src/libvips \
 && cd /src/libvips && meson setup build --prefix=$PREFIX --libdir=lib --buildtype=release \
        --default-library=static --prefer-static -Dauto_features=disabled \
        -Dmodules=disabled -Dintrospection=disabled -Ddeprecated=false -Dexamples=false \
        -Dcplusplus=false -Ddocs=false -Dcpp-docs=false -Dvapi=false \
        -Djpeg=enabled -Dpng=enabled -Dwebp=enabled -Dheif=enabled -Dlcms=enabled \
        -Dexif=enabled -Dzlib=enabled -Dnsgif=true -Dppm=true -Danalyze=false -Dradiance=false \
 && ninja -C build install
# ImageMagick 7: static, coders linked in, configuration built in, no OpenMP,
# no delegates that start other programs.
RUN git clone --depth 1 --branch 7.1.2-36 https://github.com/ImageMagick/ImageMagick.git /src/im \
 && cd /src/im \
 && ./configure --prefix=$PREFIX --disable-shared --enable-static --without-modules \
        --enable-zero-configuration --disable-openmp --disable-docs --disable-dependency-tracking \
        --with-quantum-depth=16 --enable-hdri --without-magick-plus-plus --without-perl --without-x \
        --without-bzlib --without-lzma --without-zstd --without-zip --without-xml --without-fontconfig \
        --without-freetype --without-raqm --without-gslib --without-gvc --without-rsvg --without-wmf \
        --without-pango --without-openexr --without-openjp2 --without-jxl --without-djvu --without-lqr \
        --without-fftw --without-flif --without-fpx --without-dps --without-raw --without-tiff \
        --without-jbig --without-uhdr \
        --with-heic --with-webp --with-jpeg --with-png --with-lcms --with-zlib \
 && make -j"$(nproc)" && make install \
 && $PREFIX/bin/magick -version

# ---- Rust ----
# Alpine's rust builds host tools dynamic (bindgen can load libclang); the
# target binary is static by RUSTFLAGS.
FROM cstack AS rustenv
RUN apk add --no-cache rust cargo clang22-dev
ENV PKG_CONFIG=pkg-config \
    PKG_CONFIG_ALL_STATIC=1 \
    RUSTFLAGS="-C target-feature=+crt-static"

FROM rustenv AS build
WORKDIR /w
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
RUN --mount=type=cache,target=/root/.cargo/registry \
    --mount=type=cache,target=/w/target \
    cargo test --release --target x86_64-alpine-linux-musl \
 && cargo build --release --target x86_64-alpine-linux-musl \
 && cp target/x86_64-alpine-linux-musl/release/media-processor /mmp \
 && strip /mmp && (ldd /mmp 2>&1 || true) && ls -la /mmp

# ---- runtime: the binary and an empty /tmp, nothing else ----
FROM scratch
COPY --from=build /mmp /mmp
COPY --from=build --chown=10001:10001 /tmp /tmp
USER 10001:10001
ENV MMP_LISTEN=0.0.0.0:8086 TMPDIR=/tmp
EXPOSE 8086
ENTRYPOINT ["/mmp"]
CMD ["serve"]
