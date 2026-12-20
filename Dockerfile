# Builds subs from source: `docker build -t subs .`
# A release builds the `release` target from its prebuilt Linux binaries.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p subs

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --home-dir /data --create-home subs
USER subs
WORKDIR /data
VOLUME /data
EXPOSE 8080
ENTRYPOINT ["subs"]
CMD ["serve", "--config", "/etc/subs/subs.toml"]

FROM runtime AS release
ARG TARGETARCH
COPY --chmod=755 dist/subs-${TARGETARCH} /usr/local/bin/subs

FROM runtime
COPY --from=build /src/target/release/subs /usr/local/bin/subs
