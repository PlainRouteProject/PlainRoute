FROM rust:1-slim-trixie AS builder
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates cmake g++ make \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN cargo build --locked --release && cp target/release/plainroute /plainroute

FROM debian:trixie-slim
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder --chmod=0755 /plainroute /usr/local/bin/plainroute
COPY deploy/plainroute.conf /etc/plainroute/plainroute.conf
COPY public/ /srv/plainroute/
RUN mkdir -p /var/lib/plainroute && chown 10001:10001 /var/lib/plainroute
ENV PLAINROUTE_ACME_DIR=/var/lib/plainroute/acme
USER 10001:10001
WORKDIR /etc/plainroute
EXPOSE 8080
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/plainroute"]
CMD ["run", "/etc/plainroute/plainroute.conf"]
