# Build image for Linux x86_64 and Windows (x86_64-pc-windows-gnu) betas.
FROM --platform=linux/amd64 rust:1-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends \
        pkg-config libasound2-dev libdbus-1-dev libfontconfig1-dev libfreetype-dev \
        libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev \
        mingw-w64 zip \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-pc-windows-gnu
WORKDIR /src
