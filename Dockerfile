# Evolve Drive: the storage node and the web app in one image. Multi-stage; runs as a non-root user.
#   docker build -t evolve-drive .
# The first build compiles the WebAssembly core and takes a while (about 10 minutes on a small machine).

FROM rust:1.91-bookworm AS build
RUN rustup target add wasm32-unknown-unknown \
 && cargo install wasm-bindgen-cli --version 0.2.130 --locked \
 && apt-get update && apt-get install -y --no-install-recommends binaryen \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock THIRD_PARTY.json ./
COPY vendor ./vendor
COPY crates ./crates
COPY web ./web
COPY scripts ./scripts
ENV CARGO_BUILD_JOBS=2
RUN cargo build --release --locked -p evolve-drive-node
RUN ./scripts/build-web.sh

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends curl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin evd \
 && mkdir /data && chown evd /data
COPY --from=build /src/target/release/evolve-drive-node /usr/local/bin/evolve-drive-node
COPY --from=build /src/web /app/web
COPY LICENSE NOTICE /app/
USER evd
VOLUME ["/data"]
EXPOSE 8787
HEALTHCHECK --interval=60s --timeout=5s CMD curl -fsS http://127.0.0.1:8787/v1/health >/dev/null || exit 1
# Inside the container the node listens on all interfaces; compose publishes the port on 127.0.0.1 only.
# The setup code is printed in the log on first start and kept in /data/setup-code.
ENTRYPOINT ["evolve-drive-node", "--dir", "/data", "--bind", "0.0.0.0:8787", "--allow-public", "--app", "/app/web"]
