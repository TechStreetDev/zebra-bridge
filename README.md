# zebra-bridge

Lets a web panel print on Zebra label printers (ZD420/ZD421 and other Link-OS models) plugged
into a computer by USB. One bridge serves every Zebra on its computer.

```
web panel  <--HTTPS (outbound only)--  zebra-bridge  --USB-->  Zebra printer(s)
```

The bridge only makes outbound requests, so there are no ports to open. It reports its printers,
waits for jobs from the panel, checks each printer is ready and sends the ZPL.

## Docker (Linux)

The panel generates this command for you:

```sh
docker run -d --name zebra-bridge --restart unless-stopped \
  --hostname "$(hostname)" \
  -v /dev/bus/usb:/dev/bus/usb --device-cgroup-rule='c 189:* rmw' \
  -e PANEL_URL=https://panel.example.com \
  -e BRIDGE_TOKEN=<64 hex characters> \
  ghcr.io/techstreetdev/zebra-bridge:latest
```

The USB mount and cgroup rule give the container access to printers, including ones plugged in
later. Images are built for `amd64` and `arm64` (Raspberry Pi). Docker Desktop on Windows and
macOS can't pass USB through, so run the binary there.

## Binary

```sh
cargo build --release    # needs Rust and a C compiler
zebra-bridge list        # list printers and their ids
zebra-bridge test [id]   # print a test label
zebra-bridge             # connect to the panel
```

**Windows:** in [Zadig](https://zadig.akeo.ie/), choose Options > List All Devices, pick the
Zebra (USB ID `0A5F`) and replace its driver with **WinUSB**. The printer then only prints
through the bridge; reinstall the ZDesigner driver to undo.

**Linux:** let your user open Zebra devices, then replug the printers:

```sh
echo 'SUBSYSTEM=="usb", ATTR{idVendor}=="0a5f", MODE="0660", GROUP="plugdev"' | sudo tee /etc/udev/rules.d/60-zebra.rules
sudo udevadm control --reload-rules
```

### Settings

Set these as environment variables, or as `KEY=VALUE` lines in a `zebra-bridge.env` file next to
the executable or in the working directory.

| Variable | |
|---|---|
| `PANEL_URL` | The panel's address, e.g. `https://panel.example.com` |
| `BRIDGE_TOKEN` | The print server's token, from the panel |
| `RUST_LOG` | Log level (default `info`) |

To run as a service, use [NSSM](https://nssm.cc/) on Windows
(`nssm install zebra-bridge C:\path\to\zebra-bridge.exe`), or a systemd unit on Linux with
`EnvironmentFile=/etc/zebra-bridge.env` and `Restart=always`.

## Protocol

For panel developers. Every request sends `Authorization: Bearer <BRIDGE_TOKEN>`. A 401 means
the token is unknown.

### `POST {PANEL_URL}/api/bridge/poll`

The bridge calls this in a loop:

```json
{ "hostname": "stores-pc", "version": "0.3.0", "printers": [ ... ] }
```

`printers` is sent on the first poll, every minute, after each job and when the panel asks for
it. Otherwise it is `null`. Each printer looks like this:

```json
{
  "id": "D4J213400123", "product": "ZTC ZD421-203dpi ZPL", "serial": "D4J213400123", "bus": 1, "address": 4,
  "identity": { "model": "ZD421-203dpi", "firmware": "V93.21.15Z", "dpmm": 8, "dpi": 203 },
  "status": { "paper_out": false, "paused": false, "head_open": false, ... },
  "settings": { "darkness": 15.0, "speed": 4.0, "label_top": 0, "left_position": 0 },
  "ready": true, "problems": [], "error": null
}
```

- `id` is the serial number, or `usb-<bus>-<address>` if there isn't one.
- `dpmm` is the resolution in dots per mm (8 = 203 dpi, 12 = 300 dpi).
- `settings` are the printer's own, read over SGD (`print.tone`, `media.speed`, `zpl.label_top`,
  `zpl.left_position`; offsets in dots) once when the bridge first sees it plugged in, so print
  jobs that change them don't show up here. `null` if the printer couldn't report them.

The panel holds the request open for up to about 25 seconds, then replies:

```json
{ "jobs": [{ "id": "...", "printer": "D4J213400123", "zpl": "^XA...^XZ", "check_ready": true }], "report": false }
```

`report: true` asks for fresh printer state on the next poll. Each printer runs one job at a
time, and different printers run in parallel.

### `POST {PANEL_URL}/api/bridge/results`

The bridge sends one result per job:

```json
{ "id": "...", "ok": false, "code": "not_ready", "error": "The print head is open" }
```

`code` is `not_ready` (head open, out of labels, paused), `not_connected` or `failed`.
