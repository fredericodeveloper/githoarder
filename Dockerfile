# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS build
WORKDIR /src
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

COPY . .
RUN cargo build --release

FROM debian:bookworm-slim AS runtime
# git: force-push bundles and working-tree refreshes shell out to the binary.
# libssl3 + ca-certificates: git2's HTTPS transport and TLS verification.
RUN apt-get update \
    && apt-get install -y --no-install-recommends git libssl3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN useradd --create-home --shell /usr/sbin/nologin githoarder

# libgit2 and the git CLI resolve the global config from $HOME and fail hard
# when it cannot be stat'ed; without this they'd inherit HOME=/root.
ENV HOME=/home/githoarder

COPY --from=build /src/target/release/githoarder /usr/local/bin/githoarder
COPY entrypoint.sh /entrypoint.sh
RUN chmod 755 /entrypoint.sh \
    && mkdir -p /data /backups \
    && chown githoarder:githoarder /data /backups

VOLUME ["/data", "/backups"]
EXPOSE 3000

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s \
    CMD bash -c 'exec 3<>/dev/tcp/127.0.0.1/3000' || exit 1

ENTRYPOINT ["/entrypoint.sh"]
CMD ["--host", "0.0.0.0", "--port", "3000", "--data-dir", "/data", "--backups-dir", "/backups"]