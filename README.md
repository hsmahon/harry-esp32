<p align="center">
  <img src="assets/micro-center-logo.svg" alt="Micro Center" height="54" />
  &nbsp;&nbsp;&nbsp;&nbsp;&nbsp;&nbsp;
  <img src="assets/arduino-logo.svg" alt="Arduino" height="64" />
</p>

<h1 align="center">ESP32 Bluetooth &amp; Wi-Fi Network Mapper</h1>

<p align="center">
  Real-time proximity mapping, device discovery, and live motion/presence sensing using an ESP32 over Bluetooth Low Energy (BLE) and 2.4 GHz Wi-Fi.
</p>

---

## What This Project Is

This project uses an **ESP32** (`esp32dev`, Arduino framework via PlatformIO) and a live Python terminal dashboard to **map items on and around the network using both Bluetooth and Wi-Fi**:

- **Bluetooth Low Energy (BLE) proximity radar:** Continuously runs low-duty passive BLE scans to discover nearby phones, watches, earbuds, laptops, and trackers, identifies device vendors from Bluetooth SIG manufacturer IDs, filters out multipath RSSI fades, and plots estimated distances (`0 m → 15 m`) with movement trends (`▲ closer` / `▼ away` / `• steady`).
- **Live Wi-Fi network & AP mapping:** Runs 802.11 promiscuous monitoring (auto-hopping channels `1 → 6 → 11` when passive, or locking to your router when connected), captures live per-AP RSSI directly from 802.11 beacons/probe responses, identifies router vendors via BSSID OUI lookup, reports security modes (`OPEN`, `WPA2`, `WPA3`, etc.), signal quality %, channel congestion, and estimated AP distances.
- **Fused motion & presence detection:** Combines fast-attack/fast-decay Wi-Fi traffic/RSSI & Channel State Information (CSI) changes with simultaneous BLE RSSI shifts to detect room presence and movement in real time.
- **Multi-grid terminal dashboard (`terminal_app.py`):** Displays a live status banner, Wi-Fi/CSI & BLE KPI grids, motion gauges, packet-rate & RSSI sparklines with explicit units (`pkt/s`, `dBm`, `adv/s`), a 1D proximity radar, and side-by-side BLE & Wi-Fi AP tables.

---

## Hardware Requirements

- Standard **ESP32 DevKit** (`esp32dev`, e.g., Inland / Micro Center ESP32-WROOM-32 board)
- USB data cable (micro-USB or USB-C depending on your board)

---

## Quick Start — Omarchy Linux

[Omarchy](https://omarchy.org/) is Arch Linux–based, so packages are installed with `pacman` and serial ports appear as `/dev/ttyUSB0` (or `/dev/ttyACM0`).

### 1. Install system dependencies & grant serial port access

```bash
sudo pacman -S --needed python python-pip base-devel usbutils
sudo usermod -aG uucp "$USER"
```

> Log out and log back in (or run `newgrp uucp` in your current terminal) so the `uucp` group permission takes effect.

### 2. Clone and set up the Python environment

```bash
git clone https://github.com/DylGT/harry-esp32.git
cd harry-esp32
python -m venv .venv
.venv/bin/pip install -r requirements.txt platformio
```

### 3. Find your ESP32 serial port & flash the firmware

Plug in the ESP32 and check its device path:

```bash
ls -l /dev/ttyUSB* /dev/ttyACM* 2>/dev/null
```

Build and flash (replace `/dev/ttyUSB0` if yours differs):

```bash
.venv/bin/pio run -t upload --upload-port /dev/ttyUSB0
```

### 4. Launch the live dashboard

```bash
# Passive Wi-Fi + Bluetooth radar (no Wi-Fi password required):
.venv/bin/python terminal_app.py --port /dev/ttyUSB0 --no-provision

# Full Wi-Fi CSI + Bluetooth radar (prompts for your Wi-Fi password):
.venv/bin/python terminal_app.py --port /dev/ttyUSB0
```

---

## Quick Start — macOS

### 1. Install prerequisites

Ensure Python 3.10+ and Xcode Command Line Tools are installed:

```bash
xcode-select --install 2>/dev/null || true
brew install python
```

> If your ESP32 uses a CP210x or CH340 USB-to-serial chip and doesn't show up under `/dev/cu.usbserial-*`, install the Silicon Labs CP210x VCP or WCH CH340 macOS driver and reconnect the board.

### 2. Clone and set up the Python environment

```bash
git clone https://github.com/DylGT/harry-esp32.git
cd harry-esp32
python3 -m venv .venv
.venv/bin/pip install -r requirements.txt platformio
```

### 3. Find your ESP32 serial port & flash the firmware

Plug in the ESP32 and list serial ports:

```bash
ls -l /dev/cu.usbserial-* /dev/cu.SLAB_USBtoUART* 2>/dev/null
```

Build and flash (defaults to `/dev/cu.usbserial-0001`):

```bash
.venv/bin/pio run -t upload --upload-port /dev/cu.usbserial-0001
```

### 4. Launch the live dashboard

```bash
# Passive Wi-Fi + Bluetooth radar (no Wi-Fi password required):
.venv/bin/python terminal_app.py --no-provision

# Full Wi-Fi CSI + Bluetooth radar (auto-detects your Wi-Fi SSID and prompts for password):
.venv/bin/python terminal_app.py

# Or pass the Wi-Fi password via environment variable:
WIFI_PASSWORD='your-password' .venv/bin/python terminal_app.py
```

---

## Useful CLI Options

| Flag | Default | Description |
| --- | --- | --- |
| `--port` | `/dev/cu.usbserial-0001` | Serial port for the ESP32 (`/dev/ttyUSB0` on Omarchy Linux) |
| `--no-provision` | off | Run passive Wi-Fi + BLE radar without connecting to an AP |
| `--ssid` | auto-detected | Target Wi-Fi SSID for CSI monitoring |
| `--open-network` | off | Connect to an open Wi-Fi network without a password |
| `--scan-interval` | `0` | Seconds between full Wi-Fi AP scans (`0` = initial scan + live beacons) |
| `--no-initial-scan` | off | Skip the startup Wi-Fi AP scan |
| `--tx-power` | `-59.0` | BLE reference RSSI at 1 m (dBm) |
| `--path-loss` | `2.6` | BLE indoor path-loss exponent |
| `--wifi-tx-power` | `-38.0` | Wi-Fi 2.4 GHz reference RSSI at 1 m (dBm) |
| `--wifi-path-loss` | `3.0` | Wi-Fi indoor path-loss exponent |
| `--ble-ttl` | `30.0` | Seconds before an unseen BLE device drops off the radar |
| `--ble-log <path>` | none | Log BLE sightings and distance estimates to CSV |
| `--csv-log <path>` | none | Log Wi-Fi `LIVE` telemetry to CSV |
| `--csi-log <path>` | none | Log raw Wi-Fi `CSI` frames to CSV |

---

## Project Structure

- `src/main.cpp` — ESP32 Arduino/ESP-IDF firmware (Wi-Fi promiscuous + 802.11 beacon `WDEV` tracker + CSI + continuous low-duty BLE GAP scanner)
- `platformio.ini` — PlatformIO build & `huge_app.csv` partition configuration for `esp32dev`
- `terminal_app.py` — Live Rich multi-grid terminal dashboard, RSSI outlier filter, distance estimator, and fused presence/motion engine
- `build_room.py` & `room_3d.html` — Optional CSI echo-profile processor and Three.js 3D room visualizer
- `ESP32WiFiMonitor/` — Symlink wrapper for opening `src/main.cpp` in the Arduino IDE
