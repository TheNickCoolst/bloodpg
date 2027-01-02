# docker build -t bloodpg rust
# docker run -p 127.0.0.1:5433:5433 -v bloodpg:/var/lib/bloodpg -v ./passwords:/etc/bloodpg/passwords:ro bloodpg
# The password file has to belong to user 10001 and to have mode 600. Metrics are at port 9187 of the container.
FROM rust:1.101.0-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends make
WORKDIR /src
COPY . .
RUN cargo build --release --locked && target/release/bloodpg --version

FROM debian:trixie-slim
# Time zones come from the system.
RUN apt-get update && apt-get install -y --no-install-recommends tzdata && rm -rf /var/lib/apt/lists/*
RUN useradd --uid 10001 --home-dir /var/lib/bloodpg --shell /usr/sbin/nologin bloodpg && install -d -o bloodpg -g bloodpg -m 700 /var/lib/bloodpg
COPY --from=build /src/target/release/bloodpg /usr/local/bin/bloodpg
USER bloodpg
VOLUME /var/lib/bloodpg
EXPOSE 5433 9187
STOPSIGNAL SIGTERM
# A start reads the whole database; nobody should lose patience meanwhile.
HEALTHCHECK --interval=10s --timeout=3s --start-period=10m CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/9187 && printf 'GET /healthz HTTP/1.0\\r\\n\\r\\n' >&3 && head -1 <&3 | grep -q ' 200 '"]
ENTRYPOINT ["bloodpg"]
CMD ["--host", "0.0.0.0", "--data", "/var/lib/bloodpg/data", "--backup-dir", "/var/lib/bloodpg/backups", "--backup-every", "24", "--archive", "--password-file", "/etc/bloodpg/passwords", "--metrics", "0.0.0.0:9187"]
