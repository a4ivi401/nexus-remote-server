# Build context must be the PARENT directory containing both
# nexus-remote-server/ and nexus-protocol/ (path dependency):
#   docker build -f nexus-remote-server/Dockerfile -t nexus-server ..
FROM rust:1.85-slim AS build
WORKDIR /src
COPY nexus-protocol ./nexus-protocol
COPY nexus-remote-server/Cargo.toml nexus-remote-server/Cargo.lock ./nexus-remote-server/
COPY nexus-remote-server/src ./nexus-remote-server/src
WORKDIR /src/nexus-remote-server
# dev-dependencies (the client) are not needed to build the binary.
RUN sed -i '/^\[dev-dependencies\]/,/^\[/{/^nexus-/d}' Cargo.toml \
 && cargo build --release --bin nexus-server

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --home /data nexus && mkdir -p /data && chown nexus /data
COPY --from=build /src/nexus-remote-server/target/release/nexus-server /usr/local/bin/
USER nexus
ENV NEXUS_DATA=/data
VOLUME /data
EXPOSE 7700/udp 7701/udp
ENTRYPOINT ["nexus-server"]
