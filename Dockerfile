# The image is built for the machine's own platform, x86-64 or arm64 (TARGETARCH, set by the builder: amd64, arm64).
ARG TARGETARCH

# trunk, for the build of the web UI (fluxoscope), one stage per platform; only the one needed is built.
# The checksums are those published with the release (<file>.sha256): change them with the version.
FROM scratch AS trunk-amd64
ADD --checksum=sha256:f2b4680cd239693a646a2795e4633c625328d7b2a044fbe749fa3a2fe9e7036b https://github.com/trunk-rs/trunk/releases/download/v0.21.14/trunk-x86_64-unknown-linux-gnu.tar.gz /trunk.tar.gz
FROM scratch AS trunk-arm64
ADD --checksum=sha256:b1d8e60e454f7fc182d9a4d95d1506ffbae947d8ba90f8f6f02da93b60f980f9 https://github.com/trunk-rs/trunk/releases/download/v0.21.14/trunk-aarch64-unknown-linux-gnu.tar.gz /trunk.tar.gz
FROM trunk-${TARGETARCH} AS trunk

# The Rust version is pinned, so a release builds with what it was tested with. "bookworm" has to be the
# Debian release of the image below: a server built against a newer glibc may not start there.
FROM rust:1.100.1-slim-bookworm AS builder
WORKDIR /app
# trunk and the WebAssembly target, to build the web UI (fluxoscope).
COPY --from=trunk /trunk.tar.gz /tmp/trunk.tar.gz
RUN tar -xzf /tmp/trunk.tar.gz -C /usr/local/bin trunk && rustup target add wasm32-unknown-unknown
COPY . .
RUN cargo build --release --locked -p fluxolap-server -p fluxoterm \
 && cargo run --release --locked -p xtask -- examples /app/examples-db \
 && rm -f /app/examples-db/registry.bin.zst \
 && cd crates/fluxoscope && trunk build --release --cargo-profile wasm-release --dist /app/ui

# Not pinned to a digest: a release takes Debian's security updates.
FROM debian:bookworm-slim
COPY --from=builder /app/target/release/fluxolap /usr/local/bin/fluxolap
# The terminal viewer/editor: docker exec -it <container> fluxoterm
COPY --from=builder /app/target/release/fluxoterm /usr/local/bin/fluxoterm
# The example databases, imported at startup; run with
# -e FLUXOLAP_EXAMPLES= to start without them.
COPY --from=builder /app/examples-db /usr/share/fluxolap/examples
COPY examples/README.md /usr/share/fluxolap/examples/README.md
# Licenses of the Swagger UI embedded in the binary (the API docs page).
COPY crates/fluxolap-api/assets/swagger-ui/LICENSE crates/fluxolap-api/assets/swagger-ui/NOTICE crates/fluxolap-api/assets/swagger-ui/swagger-ui-bundle.js.LICENSE.txt /usr/share/fluxolap/licenses/swagger-ui/
ENV FLUXOLAP_EXAMPLES=/usr/share/fluxolap/examples
# The web UI (fluxoscope), served at /ui.
COPY --from=builder /app/ui /usr/share/fluxolap/ui
ENV FLUXOLAP_UI_DIR=/usr/share/fluxolap/ui
# Not root. A number, so that Kubernetes' runAsNonRoot can check it. /data is there for a volume: a new
# named volume mounted on it belongs to this user; an own directory has to be made writable for it.
RUN useradd --uid 10001 --user-group --no-create-home --home-dir /data --shell /usr/sbin/nologin fluxolap \
 && install -d -o 10001 -g 10001 -m 750 /data
USER 10001:10001
EXPOSE 7777
# Whether the server answers, with bash alone (the image has no curl). The OpenAPI document is static: a load
# that holds a database's locks doesn't make the server unhealthy. Databases are loaded before it listens,
# hence the start period. A FLUXOLAP_HOST other than 0.0.0.0 or 127.0.0.1 needs a check of its own.
HEALTHCHECK --interval=30s --timeout=5s --start-period=300s --retries=3 \
  CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/${FLUXOLAP_PORT:-7777} && printf 'GET /api/v1/openapi.json HTTP/1.0\\r\\n\\r\\n' >&3 && read -r status <&3 && [[ $status == *' 200 '* ]]"]
ENTRYPOINT ["/usr/local/bin/fluxolap"]
