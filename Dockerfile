# JX Browser — REST/MCP runtime with a pinned Chrome for Testing.
#
#   docker build -t jx-browser .
#   docker run --rm -p 8080:8080 \
#     -e JX_API_TOKEN=<long-random-value> \
#     --cap-add=SYS_ADMIN \
#     -v jx-browser-data:/data \
#     jx-browser
#
# A non-loopback bind refuses to start without JX_API_TOKEN; the
# operator must set it. Chromium's sandbox needs user namespaces:
# --cap-add=SYS_ADMIN lets it work in Docker. Without it, set
# -e JX_BROWSER_NO_SANDBOX=1 instead and treat the container boundary
# (non-root user, dropped capabilities) as the sandbox — see
# docs/deployment/linux.md. Linux amd64 only (Chrome for Testing
# linux64); other architectures build from source.

# ---- build: static musl binary ----
FROM rust:bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools gcc \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# rust-toolchain.toml selects the `stable` channel, which rustup
# treats as a different toolchain from the image's versioned
# default. Copy it in before `rustup target add` so the musl
# target lands on the toolchain cargo actually uses; adding it to
# the image default left `stable` without musl std and the build
# failed with "can't find crate for `core`" (exit 101).
COPY rust-toolchain.toml ./
RUN rustup target add x86_64-unknown-linux-musl
COPY . .
RUN rustc --version && cargo --version && musl-gcc --version | head -1 \
 && rustup target list --installed \
 && cargo build --release --locked -p jx-browser \
      --target x86_64-unknown-linux-musl \
 && cp target/x86_64-unknown-linux-musl/release/jx-browser /jx-browser

# ---- runtime: Debian slim + pinned Chrome for Testing ----
FROM debian:bookworm-slim
# Pin Chrome for Testing; keep in sync with CFT_VERSION in
# .github/workflows/ci.yml and DEFAULT_CFT_VERSION in apps/cli.
ARG CFT_VERSION=159.0.8154.112
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl unzip tini \
      libnss3 libnspr4 libatk1.0-0 libatk-bridge2.0-0 libatspi2.0-0 \
      libcups2 libdrm2 libxkbcommon0 libxcomposite1 libxdamage1 \
      libxfixes3 libxrandr2 libgbm1 libasound2 libpango-1.0-0 \
      libcairo2 fonts-liberation \
 && mkdir -p /opt/jx-browser-home \
 && cd /opt/jx-browser-home \
 && curl -fsSLO "https://storage.googleapis.com/chrome-for-testing-public/${CFT_VERSION}/linux64/chrome-linux64.zip" \
 && curl -fsSLO "https://storage.googleapis.com/chrome-for-testing-public/${CFT_VERSION}/linux64/chrome-headless-shell-linux64.zip" \
 && unzip -q chrome-linux64.zip \
 && unzip -q chrome-headless-shell-linux64.zip \
 && rm -f chrome-linux64.zip chrome-headless-shell-linux64.zip \
 && useradd --create-home --uid 10001 jx \
 && mkdir -p /data \
 && chown jx:jx /data \
 && rm -rf /var/lib/apt/lists/*

COPY --from=build /jx-browser /usr/local/bin/jx-browser

# OCI metadata: registries and scanners read these for the package
# page. VERSION is passed by the release workflow (the git tag);
# local builds report "dev".
ARG VERSION=dev
LABEL org.opencontainers.image.title="JX Browser" \
      org.opencontainers.image.description="Agent-native Chromium browser runtime in Rust for AI agents — 97 MCP tools (stdio + remote HTTP), REST/WebSocket API, isolated sessions, SSRF-safe by default, TypeScript & Python SDKs." \
      org.opencontainers.image.url="https://github.com/jacxishipping/jx-browser" \
      org.opencontainers.image.source="https://github.com/jacxishipping/jx-browser" \
      org.opencontainers.image.documentation="https://github.com/jacxishipping/jx-browser/tree/master/docs" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.vendor="Jacxi Shipping"

USER jx
ENV JX_BROWSER_HOME=/opt/jx-browser-home \
    JX_BROWSER_EXECUTABLE=/opt/jx-browser-home/chrome-linux64/chrome \
    JX_HEADLESS_SHELL=/opt/jx-browser-home/chrome-headless-shell-linux64/chrome-headless-shell \
    XDG_DATA_HOME=/data \
    HOME=/home/jx
# Session profiles/downloads land in /data/jx-browser; mount a volume
# there if they must survive restarts.
VOLUME ["/data"]
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD curl -fsS http://127.0.0.1:8080/ready || exit 1
# tini reaps Chromium's children; serve handles SIGTERM itself.
ENTRYPOINT ["/usr/bin/tini", "--", "jx-browser"]
CMD ["serve", "--addr", "0.0.0.0:8080"]
