# docker build -t bloodpg .
# docker run -p 127.0.0.1:5433:5433 -v bloodpg:/var/lib/bloodpg -v ./passwords:/etc/bloodpg/passwords:ro bloodpg
# The password file has to belong to user 10001 and to have mode 600.
FROM debian:trixie-slim AS build
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates clang curl lld
COPY deploy/install-blood.sh /tmp/
RUN /tmp/install-blood.sh /opt/blood
WORKDIR /src
COPY package.blood ./
COPY src src
RUN /opt/blood/blood build --opt z --lto full -o /bloodpg && /bloodpg --version

FROM debian:trixie-slim
RUN useradd --uid 10001 --home-dir /var/lib/bloodpg --shell /usr/sbin/nologin bloodpg && install -d -o bloodpg -g bloodpg -m 700 /var/lib/bloodpg
COPY --from=build /bloodpg /usr/local/bin/bloodpg
USER bloodpg
VOLUME /var/lib/bloodpg
EXPOSE 5433
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=10s --timeout=3s CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/5433"]
ENTRYPOINT ["bloodpg"]
CMD ["--host", "0.0.0.0", "--data", "/var/lib/bloodpg/data", "--backup-dir", "/var/lib/bloodpg/backups", "--backup-every", "24", "--archive", "--password-file", "/etc/bloodpg/passwords"]
