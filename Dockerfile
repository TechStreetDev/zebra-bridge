# zebra-bridge: build, then a slim runtime image. libusb is compiled in (rusb "vendored").
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
# CA certificates, to verify the panel's HTTPS certificate
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/zebra-bridge /usr/local/bin/zebra-bridge
# Outbound only, so no ports to publish. Needs the host's USB devices, e.g.:
#   docker run --hostname "$(hostname)" -v /dev/bus/usb:/dev/bus/usb --device-cgroup-rule='c 189:* rmw' \
#     -e PANEL_URL=https://panel.example.com -e BRIDGE_TOKEN=... <image>
ENTRYPOINT ["zebra-bridge"]
CMD ["run"]
