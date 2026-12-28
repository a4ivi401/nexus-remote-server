FROM rust:1.97-slim AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# The tests are not copied; Cargo only needs their dependencies for the lock file.
RUN cargo build --release --locked --bin nexus-server

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --home /data nexus && mkdir -p /data && chown nexus /data
COPY --from=build /src/target/release/nexus-server /usr/local/bin/
USER nexus
ENV NEXUS_DATA=/data
VOLUME /data
EXPOSE 7700/udp 7701/udp
ENTRYPOINT ["nexus-server"]
