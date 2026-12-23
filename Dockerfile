FROM rust:1.100.1-bookworm AS builder

WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --locked --release -p cadet-server \
    && strip /src/target/release/cadet-server

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 cadet \
    && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin cadet \
    && mkdir -p /data \
    && chown 10001:10001 /data \
    && printf '%s\n' \
        '#!/bin/sh' \
        'set -eu' \
        'if [ "$(id -u)" -eq 0 ]; then' \
        '    db_path="${CADET_SERVER_DB:-/data/cadet.db}"' \
        '    expect=""' \
        '    for arg in "$@"; do' \
        '        if [ "$expect" = "db" ]; then' \
        '            db_path="$arg"' \
        '            expect=""' \
        '            continue' \
        '        elif [ "$expect" = "skip" ]; then' \
        '            expect=""' \
        '            continue' \
        '        fi' \
        '        case "$arg" in' \
        '            --) break ;;' \
        '            --db) expect="db" ;;' \
        '            --db=*) db_path="${arg#--db=}" ;;' \
        '            --bind|--token|--tombstone-retention-secs|--max-body-bytes) expect="skip" ;;' \
        '        esac' \
        '    done' \
        '    db_dir="$(dirname "$db_path")"' \
        '    mkdir -p "$db_dir"' \
        '    chown 10001:10001 "$db_dir"' \
        '    for f in "$db_path" "$db_path-wal" "$db_path-shm" "$db_path-journal"; do' \
        '        if [ -e "$f" ]; then' \
        '            chown 10001:10001 "$f"' \
        '        fi' \
        '    done' \
        '    exec setpriv --reuid=10001 --regid=10001 --clear-groups /usr/local/bin/cadet-server "$@"' \
        'fi' \
        'exec /usr/local/bin/cadet-server "$@"' \
        > /usr/local/bin/docker-entrypoint.sh \
    && chmod +x /usr/local/bin/docker-entrypoint.sh

COPY --from=builder /src/target/release/cadet-server /usr/local/bin/cadet-server

ENV CADET_SERVER_DB=/data/cadet.db
EXPOSE 8080
VOLUME ["/data"]

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
