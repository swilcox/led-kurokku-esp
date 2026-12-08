# Setting Up Your クロック (Kurokku)

You've got a pre-built Kurokku: an ESP32-C3 driving an LED display, with release
firmware already flashed. It just doesn't know your WiFi or where its server
lives yet. This guide gets it from that state to a working clock.

> Building the firmware from source, wiring your own hardware, or hacking on
> the code? That's the [full setup guide](docs/setup.md). You don't need any of
> it to get this device running: no Rust toolchain, no ESP-IDF.

## How it fits together

```
┌──────────────┐   HTTP poll every ~5s    ┌──────────────────────┐
│  Kurokku     │ ───────────────────────▶ │  kurokku-esp-server  │
│  (ESP32-C3)  │ ◀─────────────────────── │  (Go + Valkey)       │
└──────────────┘   JSON: what to show     └──────────────────────┘
```

The device is a thin client. It joins WiFi, syncs time over NTP, and asks the
server what to display: clock, scrolling message, animation, raw pixels, or an
OTA firmware update. With no server reachable it falls back to showing the
clock, so you can provision it before the server exists.

There are two pieces to set up, in either order:

1. **The server**: [kurokku-esp-server](https://github.com/swilcox/kurokku-esp-server)
2. **The device's config**: WiFi, server URL, device ID, timezone (written to
   flash over USB, once)

## What's in the box

- The Kurokku: ESP32-C3 board plus display. Check the label for which display:
  **MAX7219** (32×8 dot matrix) or **TM1637** (4-digit 7-segment). It matters
  in a couple of places below.
- If yours came with a Raspberry Pi, that's for running the server. See
  [Part 1](#part-1-run-the-server).

Power the device from any USB-C supply. On first boot it scrolls a banner and
then briefly shows **`NO CFG`**: it's healthy and waiting to be provisioned.

## Part 1: Run the server

Full docs live in the
[server README](https://github.com/swilcox/kurokku-esp-server#readme). The
short version is a published multi-arch image (amd64 + arm64, so a Pi 4/5 on
64-bit Raspberry Pi OS works) plus Valkey for storage:

```bash
git clone https://github.com/swilcox/kurokku-esp-server.git
cd kurokku-esp-server
docker compose -f docker-compose.prod.yml up -d
```

It listens on port **8080**, with an admin UI at `http://<server>:8080/admin`.

**Pick a stable address for it.** The device's server URL is written to flash
during provisioning and **can't be changed remotely**. If the server's IP
moves, the device stops getting instructions (it keeps showing the clock)
until you re-provision it. Use a DHCP reservation, a static IP, or a hostname
your LAN DNS resolves. `.local` (mDNS) names **won't work**: the firmware
doesn't do mDNS.

Then register the device and give it something to show, using either the
admin UI or the API:

```bash
# A playlist: alert check, clock for 30s, then pong for 15s, forever.
# Always put the alert entry first in every playlist.
curl -X PUT http://<server>:8080/api/v1/admin/playlists/default \
  -H 'Content-Type: application/json' \
  -d '{
    "name": "Default",
    "entries": [
      {"id": "e1", "position": 0, "duration_secs": 10, "widget": {"type": "alert"}},
      {"id": "e2", "position": 1, "duration_secs": 30, "widget": {"type": "clock", "format_24h": true}},
      {"id": "e3", "position": 2, "duration_secs": 15, "widget": {"type": "animation", "animation": "pong"}}
    ]
  }'

# The device. The ID must match device_id in Part 2.
curl -X PUT http://<server>:8080/api/v1/admin/devices/my-kurokku \
  -H 'Content-Type: application/json' \
  -d '{
    "name": "My Kurokku",
    "display_type": "max7219",
    "brightness": 6,
    "poll_ms": 5000,
    "playlist_id": "default"
  }'
```

Set `display_type` to `tm1637` if that's your display.

## Part 2: Provision the device

Provisioning writes your settings into the device's NVS (non-volatile storage)
partition over USB. You do this once. OTA firmware updates leave NVS alone,
so your settings survive them.

### Tools

You need [uv](https://docs.astral.sh/uv/) (runs the provisioning script and
its Python deps, nothing to `pip install`) and
[espflash](https://github.com/esp-rs/espflash) (talks to the chip over USB).
[just](https://github.com/casey/just) is optional.

```bash
# macOS
brew install uv just
cargo install espflash          # or: cargo binstall espflash

# Linux
curl -LsSf https://astral.sh/uv/install.sh | sh
cargo install espflash just
```

If you don't have Rust either, espflash also ships
[prebuilt binaries](https://github.com/esp-rs/espflash/releases).

On Linux, add yourself to the `dialout` group (or your distro's equivalent)
so you can open the serial port without root.

### Write the config

```bash
git clone https://github.com/swilcox/led-kurokku-esp.git
cd led-kurokku-esp
cp tools/devices/example.yaml tools/devices/my-kurokku.yaml
```

Edit `tools/devices/my-kurokku.yaml`. Everything in `tools/devices/` except
the template is gitignored, so your WiFi password won't end up in a commit.

```yaml
# Required
device_id: my-kurokku                 # must match what you registered on the server
wifi_ssid: YourNetwork
wifi_pass: your-password              # "" for an open network, but the key must be present
server_url: http://192.168.1.50:8080  # no trailing slash, no /api path
tz: CST6CDT,M3.2.0,M11.1.0            # POSIX TZ string, see below

# Optional
# format_24h: true                    # default true
# brightness: 4                       # 0-15, default 4 (the server can override)
# poll_ms: 5000                       # default 5000 (the server can override)
# syslog_host: 192.168.1.50:5514      # UDP syslog target; omit to disable
# ntp_server: time.example.edu        # omit for pool.ntp.org; set it if your network blocks UDP 123
# log_level: info                     # off/error/warn/info/debug/trace
```

Common `tz` values:

| Zone | `tz` |
|------|------|
| US Eastern | `EST5EDT,M3.2.0,M11.1.0` |
| US Central | `CST6CDT,M3.2.0,M11.1.0` |
| US Mountain | `MST7MDT,M3.2.0,M11.1.0` |
| Arizona | `MST7` |
| US Pacific | `PST8PDT,M3.2.0,M11.1.0` |
| UTC | `UTC0` |

The ESP32-C3 is **2.4 GHz only**. A 5 GHz-only SSID won't show up.

### Flash it

Plug the device in over USB-C, then:

```bash
just provision my-kurokku                                   # auto-detects the port
just provision my-kurokku /dev/cu.usbmodem2101              # or name it explicitly

# without just:
uv run tools/provision.py my-kurokku --port /dev/ttyACM0
```

The script builds an NVS image from your YAML and writes it to the NVS
partition at `0x9000`. The device resets afterward.

The script **replaces the whole NVS partition** each time, so always provision
from a complete YAML, never a partial one. It also wipes the WiFi radio's
calibration data, which the chip regenerates on the next boot (you'll see a
harmless `failed to load RF calibration data` warning in the log).

## Part 3: First boot

The display walks through these steps:

1. Banner (`LED クロック` on a matrix, `KUROKKU` on 7-segment)
2. `WIFI` while it associates (each failed attempt takes ~20s; after two it
   shows `NO WIFI` and keeps retrying in the background)
3. Its IP address
4. The clock, once NTP has the time, followed by whatever your server's
   playlist says

To watch the serial log (very useful the first time):

```bash
espflash monitor                 # Ctrl+R resets the chip, Ctrl+C quits
```

The first lines include the **station MAC address**. If your network needs
devices registered by MAC (campus and dorm IoT networks often do), that's the
one to register. Register it before expecting the device to join.

## Troubleshooting

| Symptom | Likely cause |
|---------|--------------|
| `NO CFG` | Not provisioned, or `wifi_ssid` is empty. Re-run provisioning. |
| `NO WIFI`, or stuck on `WIFI`, and the log shows `auth -> init` repeating | Wrong password, 5 GHz-only SSID, MAC not registered, or weak signal. Check that the board's antenna is attached if it has one. |
| Joins WiFi, shows the clock, but the server's playlist never appears | Wrong `server_url`, server unreachable from the device's network, or `device_id` not registered. The log shows the poll errors. |
| Wrong time, or no time at all | Wrong `tz` string, or NTP blocked. Set `ntp_server` to something your network allows. |
| Reboots every ~5 minutes | The firmware reboots after 60 failed polls in a row as a self-heal. The server is unreachable; see above. |
| Can't find the serial port | Try another cable (many USB-C cables are charge-only). On Linux, check your `dialout` group membership. |

## Changing settings later

The server can change these on the fly, without USB. Set them in the device
form in the admin UI, or `PUT` them on the device via the API:

- `brightness`, `poll_ms`: applied live
- `tz`, `syslog_host`: applied live and persisted to the device's flash
  (`"syslog_host": ""` turns syslog off)

The firmware also accepts `log_level` and `ntp_server` (applied on the next
reboot) in the same remote `config` block. kurokku-esp-server doesn't expose
those two yet, so for now set them in your YAML. Or add them to the server;
see [docs/server-api.md](docs/server-api.md).

Changing **WiFi credentials, server URL, or device ID** means re-provisioning
over USB: edit the YAML and run `just provision` again.

## Firmware updates (OTA)

Release builds are published on
[GitHub Releases](https://github.com/swilcox/led-kurokku-esp/releases) as
`kurokku-<display>-<version>.bin`. Pick the one that matches your display. To
update, queue an OTA from the admin UI's device page, or via the API:

```bash
curl -X POST http://<server>:8080/api/v1/admin/devices/my-kurokku/ota \
  -H 'Content-Type: application/json' \
  -d '{"url": "https://github.com/swilcox/led-kurokku-esp/releases/download/v0.5.1/kurokku-max7219-0.5.1.bin"}'
```

On its next poll the device shows `OTA...`, downloads the image (HTTPS and
GitHub's CDN redirect are fine), writes it to the inactive partition, and
reboots into it. If anything fails it shows `OTA FAIL` and keeps running the
old firmware. Your settings are untouched either way.

You can also flash a release image over USB. Write it to the first app slot,
then erase the OTA boot record so the bootloader picks that slot (settings in
NVS are untouched):

```bash
espflash write-bin 0x20000 kurokku-max7219-0.5.1.bin
espflash erase-region 0xf000 0x2000
```

Building your own firmware works too. See [docs/setup.md](docs/setup.md). Same
device, same config: firmware images are generic and contain no per-device
settings.

## Going further

- [docs/server-api.md](docs/server-api.md): every instruction type the
  firmware understands, if you want to write your own server or drive it from
  something else
- [CLAUDE.md](CLAUDE.md): the architecture notes (threads, widgets, display
  trait hierarchy)
- Display not what you expected? Both display types run the same firmware
  source, selected by cargo feature (`max7219` / `tm1637`).
