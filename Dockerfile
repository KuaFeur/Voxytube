# syntax=docker/dockerfile:1
FROM --platform=$BUILDPLATFORM rust:1-bookworm AS builder
ARG TARGETARCH
WORKDIR /build

COPY Cargo.toml ./
COPY src ./src
COPY migrations ./migrations

# Compile Rust natively on the builder CPU. This avoids running rustc under QEMU
# when producing the arm64 image on an amd64 GitHub runner.
RUN if [ "$TARGETARCH" = "arm64" ]; then \
      apt-get update \
      && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
      && rm -rf /var/lib/apt/lists/* \
      && rustup target add aarch64-unknown-linux-gnu \
      && CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
         AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
         CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
         cargo build --release --target aarch64-unknown-linux-gnu \
      && cp target/aarch64-unknown-linux-gnu/release/voxytube /build/voxytube; \
    else \
      cargo build --release \
      && cp target/release/voxytube /build/voxytube; \
    fi

FROM debian:bookworm-slim AS runtime
ENV DEBIAN_FRONTEND=noninteractive \
    PORT=8080 \
    RUST_LOG=voxytube=info,tower_http=info \
    VOXYTUBE_DATA_DIR=/home/container/data

RUN apt-get -o Acquire::Retries=2 -o Acquire::http::Timeout=30 -o Acquire::https::Timeout=30 update \
    && apt-get -o Acquire::Retries=2 -o Acquire::http::Timeout=30 -o Acquire::https::Timeout=30 install -y --no-install-recommends postgresql-common ca-certificates curl gnupg gosu bash \
    && printf '%s\\n' 'create_main_cluster = false' > /etc/postgresql-common/createcluster.conf \
    && install -d /usr/share/postgresql-common/pgdg \
    && curl --connect-timeout 10 --max-time 60 --fail --silent --show-error https://www.postgresql.org/media/keys/ACCC4CF8.asc -o /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc \
    && printf '%s\\n' 'Types: deb' 'URIs: https://apt.postgresql.org/pub/repos/apt' 'Suites: bookworm-pgdg' \
       "Architectures: $(dpkg --print-architecture)" 'Components: main' 'Signed-By: /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc' > /etc/apt/sources.list.d/pgdg.sources \
    && apt-get -o Acquire::Retries=2 -o Acquire::http::Timeout=30 -o Acquire::https::Timeout=30 update \
    && apt-get -o Acquire::Retries=2 -o Acquire::http::Timeout=30 -o Acquire::https::Timeout=30 install -y --no-install-recommends postgresql-15 postgresql-client-15 postgresql-19 postgresql-client-19 \
    && rm -rf /var/lib/apt/lists/* \
    && (getent group postgres >/dev/null || groupadd --system postgres) \
    && (getent passwd postgres >/dev/null || useradd --system --gid postgres --home-dir /var/lib/postgresql --shell /bin/bash postgres) \
    && groupadd --system voxytube \
    && useradd --system --gid voxytube --home-dir /home/container --no-create-home voxytube \
    && mkdir -p /home/container/data /opt/voxytube /var/lib/postgresql /var/run/postgresql /var/log/postgresql \
    && chown -R postgres:postgres /var/lib/postgresql /var/run/postgresql /var/log/postgresql \
    && chown -R voxytube:voxytube /home/container

COPY --from=builder /build/voxytube /usr/local/bin/voxytube
COPY docker/entrypoint.sh /usr/local/bin/voxytube-entrypoint
COPY docker/upgrade-postgres-15-to-19.sh /usr/local/bin/voxytube-upgrade-postgres-15-to-19
RUN chmod 0755 /usr/local/bin/voxytube /usr/local/bin/voxytube-entrypoint /usr/local/bin/voxytube-upgrade-postgres-15-to-19

WORKDIR /home/container
EXPOSE 8080
# Do not declare /home/container/data as a Docker VOLUME: Pelican already
# bind-mounts /home/container persistently. A nested anonymous volume would
# mask that directory and be replaced whenever Pelican recreates the container.
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/voxytube-entrypoint"]
