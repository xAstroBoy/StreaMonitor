# syntax=docker/dockerfile:1
# Headless StreaMonitor (monitor + recorder + web dashboard on port 5000).
# The dashboard is prebuilt in crates/sm-web/ui, so no Node is needed.

FROM rust:1-bookworm AS build
# wreq builds BoringSSL: cmake, clang, nasm, perl.
RUN apt-get update && apt-get install -y --no-install-recommends \
        cmake clang libclang-dev nasm perl pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release -p streamonitor --no-default-features \
 && cp target/release/StreaMonitor /usr/local/bin/streamonitor

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
        ffmpeg ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 sm
COPY --from=build /usr/local/bin/streamonitor /usr/local/bin/streamonitor

# Settings, model list and logs live in /config; recordings in /downloads.
ENV STRMNTR_CONFIG_DIR=/config \
    STRMNTR_DOWNLOAD_DIR=/downloads \
    STRMNTR_HOST=0.0.0.0 \
    STRMNTR_PORT=5000 \
    STRMNTR_WEB_ENABLED=true
VOLUME ["/config", "/downloads"]
EXPOSE 5000
USER sm
WORKDIR /config
# stdin stays open (compose: stdin_open) so the console works with `docker attach`.
ENTRYPOINT ["streamonitor", "--cli"]
