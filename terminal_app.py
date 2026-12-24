#!/usr/bin/env python3
import argparse
import csv
import getpass
import math
import os
import platform
import statistics
import subprocess
import sys
import time
from collections import Counter, deque
from contextlib import ExitStack
from dataclasses import dataclass, field
from pathlib import Path

import serial
from rich.align import Align
from rich.console import Console, Group
from rich.live import Live
from rich.panel import Panel
from rich.table import Table
from rich.text import Text


@dataclass
class LiveSample:
    timestamp: float
    channel: int
    frequency_mhz: int
    packets: int
    avg_rssi: int
    max_rssi: int
    ap_rssi: int
    mgmt: int
    data: int
    ctrl: int


@dataclass
class CsiSample:
    timestamp: float
    esp_millis: int
    channel: int
    rssi: int
    noise_floor: int
    first_word_invalid: bool
    source_mac: str
    raw: bytes
    magnitudes: list[float]


@dataclass
class BleDevice:
    mac: str
    name: str = ""
    mfg_id: str = ""
    rssi_history: deque = field(default_factory=lambda: deque(maxlen=12))
    smoothed_rssi: float = -100.0
    filtered_rssi: float = -100.0
    jitter_db: float = 0.0
    tx_power: int | None = None
    addr_type: int = 0
    first_seen: float = 0.0
    last_seen: float = 0.0
    seen_count: int = 0
    est_distance_m: float | None = None
    last_delta_db: float = 0.0
    last_delta_at: float = 0.0


@dataclass
class AccessPoint:
    ssid: str
    bssid: str
    channel: int
    frequency_mhz: int
    rssi: int
    est_distance_m: float
    auth: str = "?"
    filtered_rssi: float = -100.0
    jitter_db: float = 0.0
    rssi_history: deque = field(default_factory=lambda: deque(maxlen=12))
    last_seen: float = 0.0
    seen_count: int = 0
    dist_err_m: float | None = None


@dataclass
class PresenceReading:
    status: str
    style: str
    reason: str
    fused_motion: int
    wifi_motion: int
    ble_motion: int
    close_ble_count: int
    room_ble_count: int
    closest_m: float | None


@dataclass
class DashboardState:
    started_at: float = field(default_factory=time.monotonic)
    status: str = "starting"
    ssid: str = ""
    ip_address: str = "unknown"
    channel: int = 0
    frequency_mhz: int = 0
    monitor_state: str = "waiting"
    last_event: str = "waiting for firmware"
    samples: deque = field(default_factory=lambda: deque(maxlen=360))
    csi_samples: deque = field(default_factory=lambda: deque(maxlen=300))
    access_points: list = field(default_factory=list)
    scan_count: int | None = None
    people_label: str = ""
    ble_devices: dict = field(default_factory=dict)
    ble_ttl: float = 30.0
    ref_rssi_1m: float = -59.0
    path_loss_n: float = 2.6
    wifi_ref_rssi_1m: float = -38.0
    wifi_path_loss_n: float = 3.0
    motion_history: deque = field(default_factory=lambda: deque(maxlen=60))
    last_motion_record_at: float = 0.0
    ble_advert_timestamps: deque = field(default_factory=lambda: deque(maxlen=500))
    ble_total_unique: set = field(default_factory=set)
    wifi_peak_pps: float = 0.0
    wifi_total_packets: int = 0
    csi_energy_history: deque = field(default_factory=lambda: deque(maxlen=60))
    smoothed_motion: float = 0.0
    last_ap_scan_at: float = 0.0


def current_wifi_ssid() -> str | None:
    if platform.system() == "Darwin":
        commands = [
            ["networksetup", "-getairportnetwork", "en0"],
            ["ipconfig", "getsummary", "en0"],
        ]
    else:
        commands = [
            ["nmcli", "-t", "-f", "ACTIVE,SSID", "dev", "wifi"],
            ["iwgetid", "-r"],
        ]

    for command in commands:
        try:
            result = subprocess.run(
                command,
                check=False,
                capture_output=True,
                text=True,
                timeout=3,
            )
        except (OSError, subprocess.TimeoutExpired):
            continue

        output = result.stdout.strip()
        if result.returncode != 0 or not output:
            continue

        if command[0] == "networksetup" and ":" in output:
            value = output.split(":", 1)[1].strip()
            if value and "not associated" not in value.lower():
                return value
        elif command[0] == "ipconfig":
            for line in output.splitlines():
                if line.strip().startswith("SSID :"):
                    return line.split(":", 1)[1].strip()
        elif command[0] == "nmcli":
            for line in output.splitlines():
                if line.startswith("yes:"):
                    return line.split(":", 1)[1]
        elif command[0] == "iwgetid":
            return output

    return None


def sparkline(values: list[float], width: int = 70) -> str:
    if not values:
        return "waiting"
    blocks = "▁▂▃▄▅▆▇█"
    if len(values) > width:
        values = values[-width:]
    minimum = min(values)
    maximum = max(values)
    if math.isclose(minimum, maximum):
        return blocks[0] * len(values)
    return "".join(
        blocks[round((value - minimum) / (maximum - minimum) * (len(blocks) - 1))]
        for value in values
    )


def weighted_recent_rssi(samples: list[LiveSample], seconds: float) -> float | None:
    now = time.monotonic()
    selected = [sample for sample in samples if now - sample.timestamp <= seconds]
    total_packets = sum(sample.packets for sample in selected)
    if total_packets == 0:
        return None
    return sum(sample.avg_rssi * sample.packets for sample in selected if sample.packets) / total_packets


def packets_per_second(samples: list[LiveSample], seconds: float = 1.0) -> float:
    now = time.monotonic()
    selected = [sample for sample in samples if now - sample.timestamp <= seconds]
    if not selected:
        return 0.0
    duration = min(seconds, max(selected[-1].timestamp - selected[0].timestamp, 0.25))
    return sum(sample.packets for sample in selected) / duration


def signal_change_index(samples: list[LiveSample]) -> int:
    if len(samples) < 8:
        return 0

    now = time.monotonic()
    channel = samples[-1].channel
    same = [s for s in samples if s.channel == channel and now - s.timestamp <= 6.0]
    short = [s for s in same if now - s.timestamp <= 1.0]
    short_rssi = [s.avg_rssi for s in short if s.packets]
    base_rssi = [s.avg_rssi for s in same if s.packets]
    if len(short) < 4 or len(base_rssi) < 4:
        return 0

    rssi_shift = abs(statistics.fmean(short_rssi) - statistics.fmean(base_rssi))
    rssi_var = statistics.pvariance(short_rssi) if len(short_rssi) >= 2 else 0.0
    short_pps = len(short) / max(short[-1].timestamp - short[0].timestamp, 0.25)
    base_pps = len(same) / max(same[-1].timestamp - same[0].timestamp, 0.5)
    pps_ratio = (short_pps + 1.0) / (base_pps + 1.0)
    score = 14 * rssi_shift + 10 * math.sqrt(rssi_var) + 16 * abs(math.log(pps_ratio))
    return max(0, min(100, round(score)))


def csi_frames_per_second(samples: list[CsiSample]) -> float:
    now = time.monotonic()
    recent = [sample for sample in samples if now - sample.timestamp <= 2.0]
    if not recent:
        return 0.0
    duration = min(2.0, max(recent[-1].timestamp - recent[0].timestamp, 0.2))
    return len(recent) / duration


def csi_change_index(samples: list[CsiSample]) -> int:
    now = time.monotonic()
    recent = [s for s in samples if now - s.timestamp <= 1.2 and s.magnitudes]
    if len(recent) < 4:
        return 0
    width = min(len(s.magnitudes) for s in recent)
    normed = []
    for sample in recent:
        magnitudes = sample.magnitudes[:width]
        mean = statistics.fmean(magnitudes) or 1.0
        normed.append([value / mean for value in magnitudes])
    deltas = [
        math.sqrt(statistics.fmean((a - b) ** 2 for a, b in zip(prev, cur)))
        for prev, cur in zip(normed, normed[1:])
    ]
    rms_delta = statistics.fmean(deltas) if deltas else 0.0
    variance = statistics.fmean(
        statistics.pvariance(column) for column in zip(*normed)
    )
    score = 240 * rms_delta + 50 * math.sqrt(variance)
    return max(0, min(100, round(score)))


MFG_VENDORS = {
    "004c": "Apple",
    "0075": "Samsung",
    "00e0": "Google",
    "0006": "Microsoft",
    "0059": "Nordic",
    "02e5": "Espressif",
    "0087": "Garmin",
    "009e": "Bose",
    "012d": "Sony",
    "0046": "MediaTek",
    "000f": "Broadcom",
    "000a": "Qualcomm",
    "0002": "Intel",
    "038f": "Xiaomi",
    "0157": "Anhui Huami/Amazfit",
    "00d2": "Dialog",
    "0131": "Cypress",
    "067c": "Tile/Life360",
    "0078": "Nike",
    "00c4": "LG",
    "0171": "Amazon",
    "0310": "Fitbit",
}

BLE_EMA_ALPHA = 0.55
RADAR_MAX_M = 15.0
RADAR_WIDTH = 28
RADAR_LABEL_WIDTH = 25
RADAR_TICKS = (0, 1, 3, 6, 10, 15)
WIFI_REF_RSSI_1M = -40.0
WIFI_PATH_LOSS_N = 2.7
ZONE_STYLES = {
    "IMMEDIATE": "bold bright_green",
    "NEAR": "yellow",
    "ROOM": "cyan",
    "FAR": "dim",
}


WIFI_OUI_VENDORS = {
    # Netgear
    "00:09:5b": "Netgear", "00:0f:b5": "Netgear", "00:14:6c": "Netgear",
    "00:1e:2a": "Netgear", "00:1f:33": "Netgear", "00:22:3f": "Netgear",
    "00:24:b2": "Netgear", "00:26:f2": "Netgear", "08:36:c9": "Netgear",
    "10:0d:7f": "Netgear", "10:da:43": "Netgear", "28:c6:8e": "Netgear",
    "2c:b0:5d": "Netgear", "30:46:9a": "Netgear", "34:98:b5": "Netgear",
    "44:94:fc": "Netgear", "50:4a:6e": "Netgear", "54:07:7d": "Netgear",
    "6c:b0:ce": "Netgear", "74:44:01": "Netgear", "80:3f:5d": "Netgear",
    "84:1b:5e": "Netgear", "8c:3b:ad": "Netgear", "94:18:65": "Netgear",
    "9c:3d:cf": "Netgear", "a0:21:b7": "Netgear", "a0:40:a0": "Netgear",
    "a4:2b:8c": "Netgear", "b0:39:56": "Netgear", "b0:7f:b9": "Netgear",
    "c0:3f:0e": "Netgear", "c4:04:15": "Netgear", "cc:40:d0": "Netgear",
    "dc:ef:09": "Netgear", "e0:46:9a": "Netgear", "e0:91:f5": "Netgear",
    "e4:f4:c6": "Netgear", "f8:e4:38": "Netgear",
    # TP-Link
    "14:cc:20": "TP-Link", "18:d6:c7": "TP-Link", "1c:fa:68": "TP-Link",
    "30:de:4b": "TP-Link", "50:c7:bf": "TP-Link", "5c:89:9a": "TP-Link",
    "60:32:b1": "TP-Link", "98:de:d0": "TP-Link", "a4:2b:b0": "TP-Link",
    "b0:4e:26": "TP-Link", "b0:95:75": "TP-Link", "c0:25:e9": "TP-Link",
    "d8:0d:17": "TP-Link", "e8:de:27": "TP-Link", "ec:08:6b": "TP-Link",
    "f8:d1:11": "TP-Link",
    # Asus
    "04:d9:f5": "Asus", "0c:9d:92": "Asus", "10:7b:44": "Asus",
    "1c:87:2c": "Asus", "2c:fd:a1": "Asus", "38:d5:47": "Asus",
    "4c:ed:fb": "Asus", "50:46:5d": "Asus", "60:a4:4c": "Asus",
    "ac:22:0b": "Asus", "b0:6e:bf": "Asus", "d0:17:c2": "Asus",
    "e0:3f:49": "Asus", "f4:f2:6d": "Asus", "fc:34:97": "Asus",
    # Ubiquiti
    "00:15:6d": "Ubiquiti", "00:27:22": "Ubiquiti", "04:18:d6": "Ubiquiti",
    "18:e8:29": "Ubiquiti", "24:5a:4c": "Ubiquiti", "44:d9:e7": "Ubiquiti",
    "68:d7:9a": "Ubiquiti", "74:83:c2": "Ubiquiti", "78:8a:20": "Ubiquiti",
    "80:2a:a8": "Ubiquiti", "b4:fb:e4": "Ubiquiti", "dc:9f:db": "Ubiquiti",
    "e0:63:da": "Ubiquiti", "f0:9f:c2": "Ubiquiti", "fc:ec:da": "Ubiquiti",
    # Cisco
    "00:0c:85": "Cisco", "00:17:59": "Cisco", "00:1a:a1": "Cisco",
    "00:1b:0c": "Cisco", "00:23:5d": "Cisco", "00:24:c4": "Cisco",
    "28:94:0f": "Cisco", "3c:08:f6": "Cisco", "58:8d:09": "Cisco",
    "64:16:8d": "Cisco", "84:b8:02": "Cisco", "a0:e0:af": "Cisco",
    "c8:9c:1d": "Cisco", "d4:8c:b5": "Cisco", "e4:d3:f1": "Cisco",
    "f8:7b:20": "Cisco",
    # Arris / Commscope / Motorola cable gateways
    "00:1d:ce": "Arris", "20:3d:66": "Arris", "44:32:c8": "Arris",
    "94:cc:b9": "Arris", "a8:11:fc": "Arris", "cc:d2:81": "Arris",
    "d4:aa:5f": "Arris", "e8:3f:67": "Arris", "f8:2f:a8": "Arris",
    "00:0c:e5": "Motorola", "00:15:70": "Motorola", "20:10:7a": "Motorola",
    # Apple (AirPort / HomePod)
    "00:1c:b3": "Apple", "00:1e:c2": "Apple", "00:25:00": "Apple",
    "28:cf:e9": "Apple", "3c:15:c2": "Apple", "40:a6:d9": "Apple",
    "5c:ad:cf": "Apple", "68:96:7b": "Apple", "70:cd:60": "Apple",
    "78:ca:39": "Apple", "8c:85:90": "Apple", "98:b8:e3": "Apple",
    "a4:b1:97": "Apple", "bc:52:b7": "Apple", "d0:a6:37": "Apple",
    "e0:b9:ba": "Apple", "f0:d1:a9": "Apple",
    # Google / Nest Wifi
    "3c:5a:37": "Google", "54:60:09": "Google", "70:ee:50": "Google",
    "d8:eb:46": "Google", "f4:f5:d8": "Google", "f8:8f:ca": "Google",
    "94:eb:2c": "Google", "20:df:b9": "Google",
    # HP (printers)
    "00:17:a4": "HP", "14:cb:19": "HP", "1c:c1:de": "HP",
    "28:80:23": "HP", "38:63:bb": "HP", "6c:c2:17": "HP",
    "9c:b6:54": "HP", "b4:b5:2f": "HP", "d4:c9:ef": "HP",
    "f0:92:1c": "HP",
    # Verizon / Actiontec
    "00:26:62": "Actiontec", "10:9f:e9": "Actiontec", "20:e5:2a": "Actiontec",
    "40:4e:36": "Actiontec", "64:98:99": "Actiontec", "70:f2:20": "Actiontec",
    # Linksys
    "00:06:25": "Linksys", "00:0c:41": "Linksys", "00:12:17": "Linksys",
    "00:14:bf": "Linksys", "00:1a:70": "Linksys", "00:21:29": "Linksys",
    "00:25:9c": "Linksys", "20:aa:4b": "Linksys", "58:ef:68": "Linksys",
    "60:38:e0": "Linksys", "68:7f:74": "Linksys", "94:10:3e": "Linksys",
    "c0:56:27": "Linksys", "e8:9f:80": "Linksys",
    # D-Link
    "00:0d:88": "D-Link", "00:0f:3d": "D-Link", "00:11:95": "D-Link",
    "00:13:46": "D-Link", "00:1b:11": "D-Link", "00:1c:f0": "D-Link",
    "00:1e:58": "D-Link", "14:d6:4d": "D-Link", "1c:7e:e5": "D-Link",
    "28:10:7b": "D-Link", "34:08:04": "D-Link", "78:54:2e": "D-Link",
    "90:94:e4": "D-Link", "b8:a3:86": "D-Link", "c8:be:19": "D-Link",
    "cc:b2:55": "D-Link", "e4:6f:13": "D-Link", "ec:22:80": "D-Link",
    "f0:7d:68": "D-Link",
    # Synology
    "00:11:32": "Synology", "90:09:d0": "Synology",
    # Amazon / eero
    "44:65:0d": "Amazon", "50:dc:e7": "Amazon", "68:37:e9": "Amazon",
    "74:c2:46": "Amazon", "ac:63:be": "Amazon", "b4:7c:9c": "Amazon",
    "fc:a1:83": "Amazon",
    # Samsung
    "00:12:fb": "Samsung", "00:1d:25": "Samsung", "00:21:d1": "Samsung",
    "24:4b:81": "Samsung", "30:cd:a7": "Samsung", "50:01:bb": "Samsung",
    "6c:2f:2c": "Samsung", "84:25:db": "Samsung", "98:0c:82": "Samsung",
    "ac:5f:3e": "Samsung", "bc:8c:cd": "Samsung", "d0:22:be": "Samsung",
    "e4:7c:f9": "Samsung", "f8:04:2e": "Samsung",
    # Intel
    "00:13:e8": "Intel", "00:1b:77": "Intel", "28:b2:bd": "Intel",
    "3c:a9:f4": "Intel", "8c:8d:28": "Intel", "ac:2b:6e": "Intel",
    # Espressif
    "24:0a:c4": "Espressif", "24:6f:28": "Espressif", "24:62:ab": "Espressif",
    "30:ae:a4": "Espressif", "3c:71:bf": "Espressif", "54:43:b2": "Espressif",
    "5c:cf:7f": "Espressif", "60:01:94": "Espressif", "68:c6:3a": "Espressif",
    "7c:9e:bd": "Espressif", "84:0d:8e": "Espressif", "8c:aa:b5": "Espressif",
    "90:97:d5": "Espressif", "94:b9:7e": "Espressif", "a0:20:a6": "Espressif",
    "ac:67:b2": "Espressif", "b4:e6:2d": "Espressif", "bc:dd:c2": "Espressif",
    "c4:4f:33": "Espressif", "cc:50:e3": "Espressif", "d8:a0:1d": "Espressif",
    "dc:4f:22": "Espressif", "e0:98:06": "Espressif", "e8:db:84": "Espressif",
    "ec:fa:bc": "Espressif", "f0:08:d1": "Espressif", "fc:f5:c4": "Espressif",
    # Sagemcom / Sercomm / Technicolor
    "10:13:31": "Technicolor", "58:98:35": "Technicolor", "80:cc:9c": "Technicolor",
    "a0:b4:a5": "Technicolor", "dc:15:c8": "Technicolor", "e8:37:7a": "Technicolor",
    "f8:1e:df": "Technicolor", "3c:81:d8": "Sagemcom", "7c:03:d8": "Sagemcom",
    "d4:85:64": "Sagemcom", "10:be:f5": "Sercomm", "38:6b:1c": "Sercomm",
    "88:f7:c7": "Sercomm",
    # Zyxel / Ruckus / Aruba / Meraki / MikroTik / Huawei
    "00:19:cb": "Zyxel", "00:23:f8": "Zyxel", "40:4a:03": "Zyxel",
    "50:67:f0": "Zyxel", "5c:f4:ab": "Zyxel", "a0:e4:cb": "Zyxel",
    "bc:cf:4f": "Zyxel", "4c:9e:ff": "Zyxel",
    "00:13:92": "Ruckus", "24:79:2a": "Ruckus", "74:91:1a": "Ruckus",
    "c4:10:8a": "Ruckus", "d8:38:fc": "Ruckus", "ec:58:ea": "Ruckus",
    "00:0b:86": "Aruba", "00:1a:1e": "Aruba", "00:24:6c": "Aruba",
    "04:bd:88": "Aruba", "18:64:72": "Aruba", "20:4c:03": "Aruba",
    "24:de:c6": "Aruba", "38:17:c3": "Aruba", "6c:f3:7f": "Aruba",
    "84:d4:7e": "Aruba", "9c:1c:12": "Aruba", "a8:bd:27": "Aruba",
    "b4:5d:50": "Aruba", "d8:c7:c8": "Aruba", "f0:5c:19": "Aruba",
    "00:18:0a": "Meraki", "34:56:fe": "Meraki", "88:15:44": "Meraki",
    "ac:17:c8": "Meraki", "e0:55:3d": "Meraki", "e0:cb:bc": "Meraki",
    "00:0c:42": "MikroTik", "08:55:31": "MikroTik", "18:fd:74": "MikroTik",
    "48:8f:5a": "MikroTik", "4c:5e:0c": "MikroTik", "64:d1:54": "MikroTik",
    "6c:3b:6b": "MikroTik", "74:4d:28": "MikroTik", "78:9a:18": "MikroTik",
    "b8:69:f4": "MikroTik", "cc:2d:e0": "MikroTik", "d4:01:c3": "MikroTik",
    "dc:2c:6e": "MikroTik", "e4:8d:8c": "MikroTik",
    "00:18:82": "Huawei", "00:1e:10": "Huawei", "00:25:9e": "Huawei",
    "00:e0:fc": "Huawei", "10:1b:54": "Huawei", "28:3c:e4": "Huawei",
    "30:87:30": "Huawei", "34:6b:d3": "Huawei", "48:46:fb": "Huawei",
    "54:89:98": "Huawei", "70:8a:09": "Huawei", "78:d7:52": "Huawei",
    "84:a8:e4": "Huawei", "98:e7:f4": "Huawei", "ac:e2:15": "Huawei",
    "c8:d1:5e": "Huawei", "d0:7a:b5": "Huawei", "dc:d2:fc": "Huawei",
    "e0:24:7f": "Huawei", "e8:cd:2d": "Huawei", "f4:c7:14": "Huawei",
}

SEC_STYLES = {
    "OPEN": "bold red",
    "WEP": "yellow",
    "WPA": "yellow",
    "WPA/WPA2": "cyan",
    "WPA2": "cyan",
    "WPA2-ENT": "cyan",
    "WPA3": "green",
    "WPA2/WPA3": "green",
    "WAPI": "cyan",
}
SEC_DISPLAY = {
    "WPA/WPA2": "WPA/2",
    "WPA2/WPA3": "WPA2/3",
    "WPA2-ENT": "W2-ENT",
    "UNKNOWN": "?",
}


def wifi_channel_mhz(channel: int) -> int:
    if channel == 14:
        return 2484
    if 1 <= channel <= 13:
        return 2407 + 5 * channel
    return 0


def filter_rssi_series(values: list[int]) -> tuple[float, float]:
    """Median/MAD-filtered RSSI rejecting downward multipath fades.

    Returns (filtered_rssi, jitter_db). Recent samples are weighted slightly
    heavier so real movement still reacts fast.
    """
    if not values:
        return (-100.0, 0.0)
    if len(values) <= 2:
        return (statistics.fmean(values), 0.0)
    recent = values[-9:]
    med = statistics.median(recent)
    mad = statistics.median(abs(v - med) for v in recent)
    cutoff = med - max(6.0, 2.5 * mad)
    kept = [(i, v) for i, v in enumerate(recent) if v >= cutoff]
    if not kept:
        kept = list(enumerate(recent))
    weight_sum = sum(1.0 + i / len(recent) for i, _ in kept)
    filtered = sum(v * (1.0 + i / len(recent)) for i, v in kept) / weight_sum
    jitter = statistics.pstdev([v for _, v in kept]) if len(kept) > 1 else 0.0
    return (filtered, jitter)


def wifi_estimate_distance(
    rssi: float, ref_rssi_1m: float = -38.0, path_loss_n: float = 3.0
) -> float:
    distance = 10 ** ((ref_rssi_1m - rssi) / (10.0 * path_loss_n))
    return min(60.0, max(0.3, distance))


def signal_quality_pct(rssi: float) -> int:
    return max(0, min(100, round(2 * (rssi + 100))))


def wifi_oui_vendor(bssid: str) -> str:
    cleaned = bssid.lower().replace("-", ":")
    if len(cleaned) < 8:
        return ""
    return WIFI_OUI_VENDORS.get(cleaned[:8], "")


def ap_scan_summary(state: DashboardState) -> str:
    aps = state.access_points
    if not aps:
        return "no scan"
    open_count = sum(1 for ap in aps if ap.auth == "OPEN")
    busiest, _ = Counter(ap.channel for ap in aps).most_common(1)[0]
    return f"{len(aps)} · ch {busiest} busy · {open_count} open"


def update_access_point(
    state: DashboardState, ap: AccessPoint, rssi: int, now: float
) -> None:
    ap.last_seen = now
    ap.seen_count += 1
    ap.rssi = rssi
    ap.rssi_history.append((now, rssi))
    values = [value for _, value in ap.rssi_history]
    ap.filtered_rssi, ap.jitter_db = filter_rssi_series(values)
    ap.est_distance_m = wifi_estimate_distance(
        ap.filtered_rssi, state.wifi_ref_rssi_1m, state.wifi_path_loss_n
    )
    if len(values) >= 3:
        ap.dist_err_m = ap.est_distance_m * (
            10 ** (ap.jitter_db / (10.0 * state.wifi_path_loss_n)) - 1.0
        )
    else:
        ap.dist_err_m = None


def ap_trend(ap: AccessPoint) -> str:
    rssi = [value for _, value in ap.rssi_history]
    if len(rssi) < 3:
        return "•"
    half = len(rssi) // 2
    delta = statistics.fmean(rssi[-half:]) - statistics.fmean(rssi[:half])
    if delta >= 2.0:
        return "▲"
    if delta <= -2.0:
        return "▼"
    return "•"


def gauge_bar(score: int, width: int = 16) -> Text:
    filled = max(0, min(width, round(score / 100 * width)))
    style = "bold red" if score >= 50 else "yellow" if score >= 25 else "green"
    bar = Text()
    bar.append("█" * filled, style=style)
    bar.append("░" * (width - filled), style="dim")
    bar.append(f" {score:>3}/100", style="dim")
    return bar


def vendor_name(mfg_id: str) -> str:
    if not mfg_id:
        return ""
    return MFG_VENDORS.get(mfg_id.lower(), f"mfg:{mfg_id}")


def ble_ref_rssi(device: BleDevice, default_ref: float) -> float:
    if device.tx_power is not None:
        if -100 <= device.tx_power <= -30:
            return float(device.tx_power)
        if -20 <= device.tx_power <= 20:
            return max(-68.0, min(-48.0, device.tx_power - 69.0))
    return default_ref


def estimate_distance(smoothed_rssi: float, ref_rssi_1m: float, path_loss_n: float) -> float:
    distance = 10 ** ((ref_rssi_1m - smoothed_rssi) / (10.0 * path_loss_n))
    return min(30.0, max(0.1, distance))


def ble_zone(distance_m: float) -> str:
    if distance_m < 1.0:
        return "IMMEDIATE"
    if distance_m < 3.0:
        return "NEAR"
    if distance_m < 8.0:
        return "ROOM"
    return "FAR"


def rssi_trend_delta(device: BleDevice) -> float | None:
    rssi = [value for _, value in device.rssi_history]
    if len(rssi) < 3:
        return None
    half = len(rssi) // 2
    return statistics.fmean(rssi[-half:]) - statistics.fmean(rssi[:half])


def ble_trend(device: BleDevice) -> str:
    delta = rssi_trend_delta(device)
    if delta is None:
        return "• steady"
    if delta >= 2.5:
        return "▲ closer"
    if delta <= -2.5:
        return "▼ away"
    return "• steady"


def update_ble_device(
    state: DashboardState,
    mac: str,
    rssi: int,
    tx_power: int,
    addr_type: int,
    mfg_id: str,
    name: str,
) -> BleDevice:
    now = time.monotonic()
    device = state.ble_devices.get(mac)
    if device is None:
        device = BleDevice(mac=mac, first_seen=now)
        state.ble_devices[mac] = device
    device.last_seen = now
    device.seen_count += 1
    device.addr_type = addr_type
    state.ble_total_unique.add(mac)
    state.ble_advert_timestamps.append(now)
    if name:
        device.name = name
    if mfg_id:
        device.mfg_id = mfg_id.lower()
    device.tx_power = None if tx_power == 127 else tx_power
    device.rssi_history.append((now, rssi))
    device.filtered_rssi, device.jitter_db = filter_rssi_series(
        [value for _, value in device.rssi_history]
    )
    if device.seen_count == 1:
        device.smoothed_rssi = device.filtered_rssi
    else:
        device.last_delta_db = abs(device.filtered_rssi - device.smoothed_rssi)
        device.last_delta_at = now
        device.smoothed_rssi += BLE_EMA_ALPHA * (
            device.filtered_rssi - device.smoothed_rssi
        )
    device.est_distance_m = estimate_distance(
        device.smoothed_rssi,
        ble_ref_rssi(device, state.ref_rssi_1m),
        state.path_loss_n,
    )
    return device


def active_ble_devices(state: DashboardState) -> list[BleDevice]:
    now = time.monotonic()
    stale = [mac for mac, device in state.ble_devices.items() if now - device.last_seen > state.ble_ttl]
    for mac in stale:
        del state.ble_devices[mac]
    return sorted(
        state.ble_devices.values(),
        key=lambda device: device.est_distance_m if device.est_distance_m is not None else 999.0,
    )


def device_is_moving(device: BleDevice) -> bool:
    rssi = [value for _, value in device.rssi_history]
    if len(rssi) < 3:
        return False
    delta = rssi_trend_delta(device) or 0.0
    return statistics.pvariance(rssi) >= 4.0 or abs(delta) >= 2.5


def ble_motion_index(devices: list[BleDevice]) -> int:
    now = time.monotonic()
    nearby = [
        device
        for device in devices
        if device.est_distance_m is not None and device.est_distance_m < 8.0
    ]
    arrivals = sum(1 for device in devices if now - device.first_seen <= 10.0)
    fresh = [device for device in nearby if now - device.last_delta_at <= 1.5]
    if not nearby:
        return min(100, arrivals * 10)

    def short_std(device: BleDevice) -> float:
        recent = [value for ts, value in device.rssi_history if now - ts <= 1.5]
        return statistics.pstdev(recent) if len(recent) >= 3 else 0.0

    spiking = sum(
        1
        for device in fresh
        if device.last_delta_db >= 2.0 or short_std(device) >= 1.8
    )
    max_jump = max((device.last_delta_db for device in fresh), default=0.0)
    avg_jump = (
        statistics.fmean(device.last_delta_db for device in fresh) if fresh else 0.0
    )
    fraction = spiking / len(nearby)
    score = fraction * 55 + min(35, max_jump * 4 + avg_jump * 3) + min(10, arrivals * 5)
    return min(100, round(score))


def fused_presence(
    state: DashboardState,
    devices: list[BleDevice],
    csi_samples: list[CsiSample],
    recent_samples: list[LiveSample],
) -> PresenceReading:
    now = time.monotonic()
    csi_change = csi_change_index(csi_samples)
    wifi_motion = max(csi_change, signal_change_index(recent_samples))
    ble_motion = ble_motion_index(devices)
    csi_active = any(now - s.timestamp <= 5.0 for s in csi_samples)
    raw_fused = (
        min(100, round(0.65 * wifi_motion + 0.35 * ble_motion))
        if csi_active
        else max(wifi_motion, ble_motion)
    )
    alpha = 0.7 if raw_fused > state.smoothed_motion else 0.3
    state.smoothed_motion += alpha * (raw_fused - state.smoothed_motion)
    fused_motion = min(100, max(0, round(state.smoothed_motion)))

    distances = [d.est_distance_m for d in devices if d.est_distance_m is not None]
    close_ble_count = sum(1 for d in distances if d < 3.0)
    room_ble_count = sum(1 for d in distances if d < 8.0)
    closest_m = min(distances) if distances else None

    if fused_motion >= 25 or csi_change >= 20:
        status, style = "MOTION DETECTED", "bold red"
    elif room_ble_count > 0 or wifi_motion >= 10:
        status, style = "PRESENT (STILL)", "bold green"
    else:
        status, style = "EMPTY / QUIET", "bold blue"

    reason = f"Wi-Fi motion {wifi_motion}/100 · BLE motion {ble_motion}/100 · {room_ble_count} devices in room"
    if closest_m is not None:
        reason += f" (closest {closest_m:.1f}m)"
    return PresenceReading(
        status=status,
        style=style,
        reason=reason,
        fused_motion=fused_motion,
        wifi_motion=wifi_motion,
        ble_motion=ble_motion,
        close_ble_count=close_ble_count,
        room_ble_count=room_ble_count,
        closest_m=closest_m,
    )


def device_label(device: BleDevice) -> str:
    vendor = vendor_name(device.mfg_id)
    if device.name and vendor:
        return f"{device.name} · {vendor}"
    if device.name:
        return device.name
    if vendor:
        return f"{vendor} {device.mac}"
    return device.mac


def ble_radar_panel(devices: list[BleDevice]) -> Panel:
    ruler = ["─"] * RADAR_WIDTH
    labels = [" "] * RADAR_WIDTH
    for tick in RADAR_TICKS:
        pos = min(RADAR_WIDTH - 1, round(tick / RADAR_MAX_M * (RADAR_WIDTH - 1)))
        ruler[pos] = "┬"
        label = f"{tick}m"
        start = pos if tick != RADAR_TICKS[-1] else max(0, RADAR_WIDTH - len(label))
        for i, char in enumerate(label):
            if 0 <= start + i < RADAR_WIDTH:
                labels[start + i] = char

    body = Text()
    head = Text(f"{'[ESP32]':<24} ", style="bold cyan")
    head.append("".join(ruler), style="dim")
    body.append_text(head)
    body.append("\n")
    body.append(" " * 25 + "".join(labels).rstrip() + "\n", style="dim")

    for device in devices[:8]:
        distance = device.est_distance_m if device.est_distance_m is not None else RADAR_MAX_M
        zone = ble_zone(distance)
        style = ZONE_STYLES[zone]
        pos = min(RADAR_WIDTH - 1, round(distance / RADAR_MAX_M * (RADAR_WIDTH - 1)))
        row = Text()
        row.append(f"{device_label(device)[:24]:<24} ")
        row.append("─" * pos, style="dim")
        row.append("●", style=style)
        row.append("─" * (RADAR_WIDTH - 1 - pos), style="dim")
        row.append(f" {distance:.1f}m ")
        row.append(f"{zone:<9}", style=style)
        row.append(f" {ble_trend(device)}")
        body.append_text(row)
        body.append("\n")

    if not devices:
        body.append("no BLE devices in range yet", style="dim")
    return Panel(body, title="Proximity Radar · 0m → 15m")


def ble_adverts_per_sec(state: DashboardState, seconds: float = 5.0) -> float:
    now = time.monotonic()
    return sum(1 for t in state.ble_advert_timestamps if now - t <= seconds) / seconds


def ble_advert_rate_history(state: DashboardState, bins: int = 60, window_s: float = 30.0) -> list[float]:
    now = time.monotonic()
    bucket_s = window_s / bins
    counts = [0.0] * bins
    for t in state.ble_advert_timestamps:
        age = now - t
        if 0 <= age < window_s:
            counts[bins - 1 - int(age / bucket_s)] += 1.0
    return counts


def wifi_csi_stats_panel(
    state: DashboardState,
    recent_samples: list[LiveSample],
    latest: LiveSample | None,
    csi_samples: list[CsiSample],
    rssi: float | None,
    csi_change: int,
) -> Panel:
    grid = Table.grid(padding=(0, 1))
    grid.add_column(justify="left")
    grid.add_column(justify="right")
    grid.add_row("Wi-Fi SSID", state.ssid or "not configured")
    grid.add_row("Mode", "station" if state.status == "connected" else "passive hop")
    grid.add_row("Status · IP", f"{state.status} · {state.ip_address}")
    grid.add_row("Channel · MHz", f"ch {state.channel or '—'} · {state.frequency_mhz or '—'} MHz")
    grid.add_row(
        "Packets/sec",
        f"{packets_per_second(recent_samples):.0f} pkt/s · peak {state.wifi_peak_pps:.0f}",
    )
    grid.add_row("Total packets", f"{state.wifi_total_packets} pkt")
    grid.add_row("AP RSSI", f"{latest.ap_rssi} dBm" if latest else "waiting")
    observed = (
        f"{rssi:.1f} dBm (max {latest.max_rssi})"
        if rssi is not None and latest is not None
        else "no packets"
    )
    grid.add_row("Observed RSSI", observed)
    grid.add_row("CSI fps", f"{csi_frames_per_second(csi_samples):.1f} fps")
    grid.add_row(
        "Subcarriers",
        str(len(csi_samples[-1].magnitudes)) if csi_samples else "waiting",
    )
    if csi_samples:
        last_csi = csi_samples[-1]
        grid.add_row("CSI noise floor", f"{last_csi.noise_floor} dBm")
        grid.add_row("CSI SNR", f"{last_csi.rssi - last_csi.noise_floor} dB")
    else:
        grid.add_row("CSI noise floor", "waiting")
        grid.add_row("CSI SNR", "waiting")
    grid.add_row("CSI change", f"{csi_change}/100")
    grid.add_row("APs scanned", ap_scan_summary(state))
    closest = min(state.access_points, key=lambda ap: ap.est_distance_m, default=None)
    closest_ap = (
        f"{closest.ssid or '<hidden>'} · {closest.est_distance_m:.0f}m"
        if closest is not None
        else "none"
    )
    grid.add_row("Closest AP", closest_ap)
    return Panel(grid, title="Wi-Fi & CSI Stats")


def ble_stats_panel(state: DashboardState, devices: list[BleDevice]) -> Panel:
    distances = sorted(d.est_distance_m for d in devices if d.est_distance_m is not None)
    zone_counts = {zone: 0 for zone in ZONE_STYLES}
    for distance in distances:
        zone_counts[ble_zone(distance)] += 1
    moving = sum(1 for device in devices if device_is_moving(device))
    vendors: dict[str, int] = {}
    for device in devices:
        label = vendor_name(device.mfg_id) or "unknown"
        vendors[label] = vendors.get(label, 0) + 1
    top_vendors = sorted(vendors.items(), key=lambda kv: -kv[1])[:3]
    vendor_text = " · ".join(f"{name}: {count}" for name, count in top_vendors) or "none"

    grid = Table.grid(padding=(0, 1))
    grid.add_column(justify="left")
    grid.add_column(justify="right")
    grid.add_row("Active devices", str(len(devices)))
    grid.add_row("Session unique", str(len(state.ble_total_unique)))
    grid.add_row("Adverts/sec", f"{ble_adverts_per_sec(state):.1f}")
    grid.add_row("Closest", f"{distances[0]:.1f} m" if distances else "none")
    grid.add_row("Median dist", f"{statistics.median(distances):.1f} m" if distances else "none")
    grid.add_row(
        "Zones",
        f"Imm {zone_counts['IMMEDIATE']} · Near {zone_counts['NEAR']} · "
        f"Room {zone_counts['ROOM']} · Far {zone_counts['FAR']}",
    )
    grid.add_row("Moving devices", str(moving))
    grid.add_row("Top vendors", vendor_text)
    return Panel(grid, title="Bluetooth (BLE) Stats")


def motion_scores_panel(
    state: DashboardState,
    presence: PresenceReading,
    csi_change: int,
    wifi_traffic_index: int,
    devices: list[BleDevice],
) -> Panel:
    now = time.monotonic()
    arrivals = sum(1 for device in devices if now - device.first_seen <= 10.0)
    grid = Table.grid(padding=(0, 1))
    grid.add_column(justify="left")
    grid.add_column(justify="right")
    grid.add_row("Fused Motion", gauge_bar(presence.fused_motion, width=12))
    grid.add_row("Wi-Fi CSI", gauge_bar(csi_change, width=12))
    grid.add_row("Wi-Fi Traffic", gauge_bar(wifi_traffic_index, width=12))
    grid.add_row("BLE Activity", gauge_bar(presence.ble_motion, width=12))
    grid.add_row("Motion History", sparkline(list(state.motion_history)))
    grid.add_row("New BLE (10s)", str(arrivals))
    return Panel(grid, title="Motion & Presence Scores")


def packet_mix_bar(label: str, count: int, total: int, duration_s: float, style: str) -> Text:
    width = 8
    filled = round(count / total * width) if total else 0
    pct = count / total * 100 if total else 0.0
    pps = count / duration_s if duration_s > 0.05 else 0.0
    bar = Text()
    bar.append(f"{label:<5}")
    bar.append("█" * filled, style=style)
    bar.append("░" * (width - filled), style="dim")
    bar.append(f" {count} pkt ({pct:.0f}% · {pps:.1f} pkt/s)", style="dim")
    return bar


def signal_activity_panel(
    state: DashboardState,
    recent_samples: list[LiveSample],
    csi_samples: list[CsiSample],
) -> Panel:
    now = time.monotonic()
    windowed = [s for s in recent_samples if now - s.timestamp <= 3.0]
    mgmt = sum(s.mgmt for s in windowed)
    data = sum(s.data for s in windowed)
    ctrl = sum(s.ctrl for s in windowed)
    total = mgmt + data + ctrl
    mix_secs = (
        max(windowed[-1].timestamp - windowed[0].timestamp, 0.2)
        if len(windowed) >= 2
        else 0.0
    )
    mix_pps = total / mix_secs if mix_secs else 0.0

    # LIVE arrives every ~100 ms, so per-sample packets x10 = instantaneous pkt/s
    inst_pps = [s.packets * 10.0 for s in recent_samples]
    now_pps = inst_pps[-1] if inst_pps else 0.0
    avg_pps = statistics.fmean(inst_pps) if inst_pps else 0.0
    last_pkt = recent_samples[-1].packets if recent_samples else 0

    rssi_vals = [s.avg_rssi for s in recent_samples if s.packets]
    now_rssi = (
        weighted_recent_rssi(recent_samples, 1.0)
        if weighted_recent_rssi(recent_samples, 1.0) is not None
        else (rssi_vals[-1] if rssi_vals else -127)
    )
    avg_rssi = weighted_recent_rssi(recent_samples, 10.0)
    if avg_rssi is None and rssi_vals:
        avg_rssi = statistics.fmean(rssi_vals)

    grid = Table.grid(expand=True)
    grid.add_column()
    grid.add_row(Text("Wi-Fi Packet Rate", style="bold"))
    if inst_pps:
        grid.add_row(
            f"now {now_pps:.0f} · avg {avg_pps:.1f} · "
            f"min {min(inst_pps):.0f} / max {max(inst_pps):.0f} pkt/s"
        )
        grid.add_row(
            f"last 100ms: {last_pkt} pkt · peak {state.wifi_peak_pps:.0f} pkt/s · "
            f"total {state.wifi_total_packets} pkt",
            style="dim",
        )
    else:
        grid.add_row("no packets observed")
    grid.add_row(sparkline([s.packets for s in recent_samples], width=40))
    grid.add_row(Text("Wi-Fi RSSI", style="bold"))
    if rssi_vals:
        grid.add_row(
            f"now {now_rssi:.0f} dBm · avg {avg_rssi:.1f} dBm · "
            f"min {min(rssi_vals)} / max {max(rssi_vals)} dBm"
        )
    else:
        grid.add_row("no packets observed")
    grid.add_row(sparkline([s.avg_rssi if s.packets else -127 for s in recent_samples], width=40))
    if csi_samples:
        energy = list(state.csi_energy_history)
        grid.add_row(Text("CSI Energy", style="bold"))
        if energy:
            grid.add_row(
                f"now {energy[-1]:.1f} mag · avg {statistics.fmean(energy):.1f} mag · "
                f"{csi_frames_per_second(csi_samples):.1f} fps"
            )
        grid.add_row(sparkline(energy, width=40))
    else:
        grid.add_row(Text("BLE Adverts", style="bold"))
        history = ble_advert_rate_history(state)
        peak_adv = max(history) * 2.0 if history else 0.0
        grid.add_row(
            f"now {ble_adverts_per_sec(state, 1.0):.1f} adv/s · "
            f"avg {ble_adverts_per_sec(state):.1f} adv/s · peak {peak_adv:.1f} adv/s"
        )
        grid.add_row(sparkline(history, width=40))
    grid.add_row(Text(f"Packet mix ({mix_secs:.1f}s · {total} pkt · {mix_pps:.1f} pkt/s)", style="bold"))
    grid.add_row(packet_mix_bar("MGMT", mgmt, total, mix_secs, "cyan"))
    grid.add_row(packet_mix_bar("DATA", data, total, mix_secs, "green"))
    grid.add_row(packet_mix_bar("CTRL", ctrl, total, mix_secs, "yellow"))
    return Panel(grid, title="Live Signal Sparklines & Packet Mix")


def ble_table(devices: list[BleDevice]) -> Table:
    table = Table(title="Nearby BLE Devices · by distance", expand=True)
    table.add_column("Device", overflow="ellipsis", no_wrap=True, min_width=10, max_width=12)
    table.add_column("Zone", no_wrap=True)
    table.add_column("Dist", justify="right", no_wrap=True)
    table.add_column("Bar", no_wrap=True)
    table.add_column("RSSI", justify="right", no_wrap=True)
    table.add_column("Trend", no_wrap=True)
    table.add_column("Seen", justify="right", no_wrap=True)
    now = time.monotonic()
    for device in devices[:12]:
        distance = device.est_distance_m
        zone = ble_zone(distance) if distance is not None else "FAR"
        style = ZONE_STYLES[zone]
        if distance is not None:
            filled = max(0, min(6, round((1.0 - distance / RADAR_MAX_M) * 6)))
            visual = Text("█" * filled + "░" * (6 - filled), style=style)
            dist_text = f"{distance:.1f}m"
        else:
            visual = Text("░" * 6, style="dim")
            dist_text = "?"
        rssi_cell = f"{device.smoothed_rssi:.0f}"
        if device.seen_count >= 3:
            rssi_cell += f"±{device.jitter_db:.0f}"
        table.add_row(
            device_label(device),
            Text(zone, style=style),
            dist_text,
            visual,
            rssi_cell,
            ble_trend(device),
            f"{now - device.last_seen:.0f}s",
        )
    if not devices:
        table.add_row("No BLE devices heard yet", "", "", "", "", "", "")
    return table


def ap_table(state: DashboardState) -> Table:
    now = time.monotonic()
    aps = sorted(state.access_points, key=lambda ap: -ap.filtered_rssi)[:12]
    age = ""
    if state.last_ap_scan_at:
        age = f" · {now - state.last_ap_scan_at:.0f}s ago"
    if state.access_points:
        count = len(state.access_points)
        open_count = sum(1 for ap in state.access_points if ap.auth == "OPEN")
        busiest, _ = Counter(ap.channel for ap in state.access_points).most_common(1)[0]
        title = f"Nearby Wi-Fi APs · {count} found ({open_count} open · busiest ch {busiest}){age}"
    else:
        title = f"Nearby Wi-Fi APs{age}"
    table = Table(title=title, expand=True)
    table.add_column("SSID", overflow="ellipsis", no_wrap=True, max_width=9)
    table.add_column("Sec", no_wrap=True)
    table.add_column("Ch", justify="right", no_wrap=True)
    table.add_column("Dist", justify="right", no_wrap=True)
    table.add_column("Qual", no_wrap=True)
    table.add_column("Sig·Age", justify="right", no_wrap=True)
    table.add_column("Vendor / BSSID", overflow="ellipsis", no_wrap=True, max_width=14)
    for ap in aps:
        sec = SEC_DISPLAY.get(ap.auth, ap.auth)
        sec_style = SEC_STYLES.get(ap.auth, "dim")
        quality = signal_quality_pct(ap.filtered_rssi)
        qual = Text(f"{quality}%", style="green" if quality >= 60 else "yellow" if quality >= 30 else "red")
        trend = ap_trend(ap)
        trend_style = "green" if trend == "▲" else "red" if trend == "▼" else "dim"
        qual.append(trend, style=trend_style)
        if ap.dist_err_m is not None:
            dist = (
                f"{ap.est_distance_m:.1f}±{ap.dist_err_m:.0f}m"
                if ap.est_distance_m < 10
                else f"{ap.est_distance_m:.0f}±{ap.dist_err_m:.0f}m"
            )
        else:
            dist = f"{ap.est_distance_m:.1f}m" if ap.est_distance_m < 10 else f"{ap.est_distance_m:.0f}m"
        last_age = now - ap.last_seen if ap.last_seen else 0.0
        vendor = wifi_oui_vendor(ap.bssid)
        vendor_text = f"{vendor} {ap.bssid[-5:]}" if vendor else ap.bssid
        table.add_row(
            ap.ssid or "<hidden>",
            Text(sec, style=sec_style),
            str(ap.channel),
            dist,
            qual,
            f"{ap.filtered_rssi:.0f}·{last_age:.0f}s",
            vendor_text,
        )
    if not aps:
        table.add_row("No scan yet", "", "", "", "", "", "")
    return table


def make_dashboard(state: DashboardState) -> Group:
    elapsed = int(time.monotonic() - state.started_at)
    now = time.monotonic()
    recent_samples = list(state.samples)
    latest = recent_samples[-1] if recent_samples else None
    csi_samples = list(state.csi_samples)
    rssi = weighted_recent_rssi(recent_samples, 2.0)
    change_index = signal_change_index(recent_samples)
    csi_change = csi_change_index(csi_samples)
    ble_devices = active_ble_devices(state)
    presence = fused_presence(state, ble_devices, csi_samples, recent_samples)

    if now - state.last_motion_record_at >= 0.2:
        state.last_motion_record_at = now
        state.motion_history.append(presence.fused_motion)

    status_text = Text(justify="center")
    status_text.append(presence.status + "\n", style=presence.style)
    status_text.append_text(gauge_bar(presence.fused_motion, width=30))
    status_text.append("\n")
    reason = (
        f"Wi-Fi motion {presence.wifi_motion}/100 · BLE motion {presence.ble_motion}/100 · "
        f"{presence.room_ble_count} devices in room"
    )
    if presence.closest_m is not None:
        reason += f" (closest {presence.closest_m:.1f}m)"
    reason += f" · up {elapsed}s"
    status_text.append(reason, style="dim")
    banner = Panel(Align.center(status_text), title="Presence & motion")

    row1 = Table.grid(expand=True, padding=(0, 1))
    row1.add_column(ratio=1)
    row1.add_column(ratio=1)
    row1.add_column(ratio=1)
    row1.add_row(
        wifi_csi_stats_panel(state, recent_samples, latest, csi_samples, rssi, csi_change),
        ble_stats_panel(state, ble_devices),
        motion_scores_panel(state, presence, csi_change, change_index, ble_devices),
    )

    row2 = Table.grid(expand=True, padding=(0, 1))
    row2.add_column(ratio=3)
    row2.add_column(ratio=2)
    row2.add_row(
        ble_radar_panel(ble_devices),
        signal_activity_panel(state, recent_samples, csi_samples),
    )

    row3 = Table.grid(expand=True, padding=(0, 1))
    row3.add_column(ratio=21)
    row3.add_column(ratio=20)
    row3.add_row(ble_table(ble_devices), ap_table(state))

    footer = Text(
        "Ctrl+C exits · BLE & Wi-Fi distances are RSSI-based estimates · "
        "motion index is not a person count",
        style="dim",
    )

    return Group(banner, row1, row2, row3, Panel(Align.center(footer), style="dim"))



def csi_magnitudes(raw: bytes, first_word_invalid: bool) -> list[float]:
    values = memoryview(raw).cast("b")
    start = 4 if first_word_invalid else 0
    return [math.hypot(values[i], values[i + 1]) for i in range(start, len(values) - 1, 2)]


def parse_line(line: str, state: DashboardState) -> CsiSample | BleDevice | None:
    fields = line.strip().split(",")
    if not fields or fields[0] == "":
        return

    kind = fields[0]
    if kind == "BOOT":
        state.last_event = "firmware booted"
    elif kind == "EVENT" and len(fields) >= 2:
        event = fields[1]
        if event == "CONNECTED" and len(fields) >= 6:
            state.status = "connected"
            state.ip_address = fields[2]
            state.channel = int(fields[3])
            state.frequency_mhz = int(fields[4])
            state.ssid = ",".join(fields[5:])
            state.monitor_state = "monitoring"
            state.last_event = f"connected on channel {state.channel}"
        elif event == "DISCONNECTED":
            state.status = "disconnected"
            state.monitor_state = "not monitoring"
            state.last_event = "disconnected"
        elif event == "CONNECTING":
            state.status = "connecting"
            state.last_event = "connecting"
    elif kind == "STATUS" and len(fields) >= 6:
        state.status = fields[1]
        state.channel = int(fields[2])
        state.frequency_mhz = int(fields[3])
        state.ip_address = fields[4]
        state.monitor_state = fields[5]
    elif kind == "LIVE" and len(fields) >= 11:
        sample = LiveSample(
            timestamp=time.monotonic(),
            channel=int(fields[2]),
            frequency_mhz=int(fields[3]),
            packets=int(fields[4]),
            avg_rssi=int(fields[5]),
            max_rssi=int(fields[6]),
            ap_rssi=int(fields[7]),
            mgmt=int(fields[8]),
            data=int(fields[9]),
            ctrl=int(fields[10]),
        )
        state.samples.append(sample)
        state.wifi_total_packets += sample.packets
        state.wifi_peak_pps = max(state.wifi_peak_pps, sample.packets * 4.0)
        if sample.channel:
            state.channel = sample.channel
            state.frequency_mhz = sample.frequency_mhz
    elif kind == "CSI" and len(fields) == 9:
        length = int(fields[6])
        if not 0 < length <= 384 or len(fields[8]) != 2 * length:
            raise ValueError("Invalid CSI length")
        raw = bytes.fromhex(fields[8])
        if len(raw) != length or fields[5] not in ("0", "1"):
            raise ValueError("Invalid CSI data")
        if len(fields[7]) != 12 or len(bytes.fromhex(fields[7])) != 6:
            raise ValueError("Invalid CSI source MAC")
        first_word_invalid = fields[5] == "1"
        csi_sample = CsiSample(
            timestamp=time.monotonic(),
            esp_millis=int(fields[1]),
            channel=int(fields[2]),
            rssi=int(fields[3]),
            noise_floor=int(fields[4]),
            first_word_invalid=first_word_invalid,
            source_mac=fields[7],
            raw=raw,
            magnitudes=csi_magnitudes(raw, first_word_invalid),
        )
        if not 0 <= csi_sample.esp_millis <= 0xffffffff or not 0 <= csi_sample.channel <= 255:
            raise ValueError("Invalid CSI timestamp or channel")
        if not -128 <= csi_sample.rssi <= 127 or not -128 <= csi_sample.noise_floor <= 127:
            raise ValueError("Invalid CSI signal level")
        state.csi_samples.append(csi_sample)
        state.csi_energy_history.append(
            statistics.fmean(csi_sample.magnitudes) if csi_sample.magnitudes else 0.0
        )
        return csi_sample
    elif kind == "BLE" and len(fields) >= 8:
        if len(fields[2]) != 12:
            raise ValueError("Invalid BLE MAC")
        device = update_ble_device(
            state,
            mac=fields[2],
            rssi=int(fields[3]),
            tx_power=int(fields[4]),
            addr_type=int(fields[5]),
            mfg_id=fields[6],
            name=",".join(fields[7:]).strip(),
        )
        return device
    elif kind == "SCAN" and len(fields) >= 2:
        state.scan_count = int(fields[1])
        state.access_points.clear()
        state.last_ap_scan_at = time.monotonic()
        state.last_event = f"scan found {state.scan_count} networks"
    elif kind == "AP" and len(fields) >= 7:
        rssi = int(fields[6])
        now = time.monotonic()
        ap = AccessPoint(
            ssid=fields[3],
            bssid=fields[2],
            channel=int(fields[4]),
            frequency_mhz=int(fields[5]),
            rssi=rssi,
            est_distance_m=0.0,
            auth=fields[7] if len(fields) >= 8 and fields[7] else "?",
            filtered_rssi=float(rssi),
            last_seen=now,
            seen_count=1,
        )
        ap.rssi_history.append((now, rssi))
        ap.est_distance_m = wifi_estimate_distance(
            float(rssi), state.wifi_ref_rssi_1m, state.wifi_path_loss_n
        )
        state.access_points.append(ap)
    elif kind == "WDEV" and len(fields) >= 6:
        bssid_hex = fields[2].lower()
        if len(bssid_hex) != 12:
            return
        rssi = int(fields[3])
        channel = int(fields[4])
        frame_kind = fields[5][:1]
        now = time.monotonic()
        ap = next(
            (
                a
                for a in state.access_points
                if a.bssid.replace(":", "").lower() == bssid_hex
            ),
            None,
        )
        if ap is None:
            if frame_kind not in ("B", "P"):
                return
            ap = AccessPoint(
                ssid="<beacon>",
                bssid=":".join(
                    bssid_hex[i : i + 2] for i in range(0, 12, 2)
                ).upper(),
                channel=channel,
                frequency_mhz=wifi_channel_mhz(channel),
                rssi=rssi,
                est_distance_m=0.0,
                auth="?",
            )
            state.access_points.append(ap)
        update_access_point(state, ap, rssi, now)
    elif kind == "ERROR" and len(fields) >= 2:
        state.last_event = fields[1]


def send_credentials(port: serial.Serial, ssid: str, password: str) -> None:
    if "\t" in ssid or "\t" in password or "\n" in ssid or "\n" in password:
        raise ValueError("SSID/password cannot contain tabs or newlines")
    port.write(f"WIFI\t{ssid}\t{password}\n".encode("utf-8"))
    port.flush()


LIVE_HEADER = [
    "host_time",
    "esp_millis",
    "people_label",
    "channel",
    "frequency_mhz",
    "packets_250ms",
    "avg_rssi",
    "max_rssi",
    "ap_rssi",
    "management_packets",
    "data_packets",
    "control_packets",
]

CSI_HEADER = [
    "host_time",
    "esp_millis",
    "channel",
    "rssi",
    "noise_floor",
    "first_word_invalid",
    "source_mac",
    "csi_hex",
]

BLE_HEADER = [
    "host_time",
    "esp_millis",
    "mac",
    "rssi",
    "tx_power",
    "addr_type",
    "mfg_id",
    "name",
    "est_distance_m",
]


def open_csv_log(stack: ExitStack, path: str, header: list[str]):
    csv_path = Path(path)
    csv_path.parent.mkdir(parents=True, exist_ok=True)
    needs_header = not csv_path.exists() or csv_path.stat().st_size == 0
    log_file = stack.enter_context(csv_path.open("a", newline=""))
    writer = csv.writer(log_file)
    if needs_header:
        writer.writerow(header)
        log_file.flush()
    return log_file, writer


def write_csi_sample(writer: csv.writer, sample: CsiSample) -> None:
    writer.writerow(
        [
            time.time(),
            sample.esp_millis,
            sample.channel,
            sample.rssi,
            sample.noise_floor,
            int(sample.first_word_invalid),
            sample.source_mac,
            sample.raw.hex(),
        ]
    )


def write_ble_sample(writer: csv.writer, line: str, device: BleDevice) -> None:
    fields = line.strip().split(",")
    if len(fields) < 8 or fields[0] != "BLE":
        return
    writer.writerow(
        [
            time.time(),
            fields[1],
            device.mac,
            fields[3],
            fields[4],
            fields[5],
            fields[6],
            device.name,
            f"{device.est_distance_m:.2f}" if device.est_distance_m is not None else "",
        ]
    )


def write_live_sample(writer: csv.writer, line: str, people_label: int | None) -> None:
    fields = line.strip().split(",")
    if len(fields) < 11 or fields[0] != "LIVE":
        return
    writer.writerow(
        [
            time.time(),
            fields[1],
            people_label if people_label is not None else "",
            fields[2],
            fields[3],
            fields[4],
            fields[5],
            fields[6],
            fields[7],
            fields[8],
            fields[9],
            fields[10],
        ]
    )


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Live ESP32 Wi-Fi channel/RSSI terminal monitor"
    )
    parser.add_argument("--port", default="/dev/cu.usbserial-0001")
    parser.add_argument("--baud", type=int, default=115200)
    parser.add_argument("--ssid", help="Wi-Fi SSID; defaults to this computer's current network")
    parser.add_argument(
        "--password-env",
        default="WIFI_PASSWORD",
        help="Environment variable containing the Wi-Fi password",
    )
    parser.add_argument(
        "--no-provision",
        action="store_true",
        help="Do not send Wi-Fi credentials to the ESP32",
    )
    parser.add_argument(
        "--open-network",
        action="store_true",
        help="Connect with an empty password",
    )
    parser.add_argument(
        "--scan-interval",
        type=float,
        default=0,
        help="Seconds between access-point scans; 0 keeps live monitoring continuous",
    )
    parser.add_argument("--csv-log", help="Append LIVE telemetry samples to this CSV file")
    parser.add_argument("--csi-log", help="Append CSI frames to this CSV file")
    parser.add_argument("--ble-log", help="Append BLE advertisements to this CSV file")
    parser.add_argument(
        "--ble-ttl",
        type=float,
        default=30.0,
        help="Seconds before an unseen BLE device leaves the active view",
    )
    parser.add_argument(
        "--tx-power",
        type=float,
        default=-59.0,
        help="Reference RSSI at 1 m in dBm for BLE distance estimation",
    )
    parser.add_argument(
        "--path-loss",
        type=float,
        default=2.6,
        help="Path-loss exponent for BLE distance estimation",
    )
    parser.add_argument(
        "--wifi-tx-power",
        type=float,
        default=-38.0,
        help="Reference RSSI at 1 m in dBm for Wi-Fi AP distance estimation",
    )
    parser.add_argument(
        "--wifi-path-loss",
        type=float,
        default=3.0,
        help="Path-loss exponent for Wi-Fi AP distance estimation",
    )
    parser.add_argument(
        "--no-initial-scan",
        action="store_true",
        help="Skip the one-shot access-point scan sent right after connecting",
    )
    parser.add_argument(
        "--people-label",
        type=int,
        help="Known number of people for calibration; written to CSV only",
    )
    args = parser.parse_args()
    log_paths = [
        Path(path).resolve()
        for path in (args.csv_log, args.csi_log, args.ble_log)
        if path
    ]
    if len(log_paths) != len(set(log_paths)):
        parser.error("--csv-log, --csi-log and --ble-log must use different files")

    console = Console()
    state = DashboardState()
    state.ble_ttl = args.ble_ttl
    state.ref_rssi_1m = args.tx_power
    state.path_loss_n = args.path_loss
    state.wifi_ref_rssi_1m = args.wifi_tx_power
    state.wifi_path_loss_n = args.wifi_path_loss
    if args.people_label is not None:
        state.people_label = str(args.people_label)

    try:
        serial_port = serial.Serial(args.port, args.baud, timeout=0.05)
    except serial.SerialException as error:
        console.print(f"[red]Could not open {args.port}: {error}[/red]")
        return 2

    time.sleep(2.0)
    serial_port.reset_input_buffer()

    if not args.no_initial_scan:
        serial_port.write(b"SCAN\n")

    if not args.no_provision:
        ssid = args.ssid or current_wifi_ssid()
        if not ssid:
            console.print("[yellow]Could not detect the current Wi-Fi SSID.[/yellow]")
            ssid = input("Wi-Fi SSID: ").strip()

        password = ""
        if not args.open_network:
            password = os.environ.get(args.password_env)
            if password is None:
                password = getpass.getpass(f"Password for {ssid}: ")

        try:
            send_credentials(serial_port, ssid, password)
            state.ssid = ssid
        except (serial.SerialException, ValueError) as error:
            serial_port.close()
            console.print(f"[red]Could not send Wi-Fi credentials: {error}[/red]")
            return 2

    resources = ExitStack()
    resources.callback(serial_port.close)
    try:
        try:
            if args.csv_log:
                csv_log_file, csv_writer = open_csv_log(resources, args.csv_log, LIVE_HEADER)
            if args.csi_log:
                csi_log_file, csi_writer = open_csv_log(resources, args.csi_log, CSI_HEADER)
            if args.ble_log:
                ble_log_file, ble_writer = open_csv_log(resources, args.ble_log, BLE_HEADER)
        except OSError as error:
            console.print(f"[red]Could not open CSV log: {error}[/red]")
            return 2

        with Live(make_dashboard(state), console=console, refresh_per_second=12, screen=True) as live:
            next_scan = (
                time.monotonic() + args.scan_interval if args.scan_interval > 0 else None
            )
            while True:
                while serial_port.in_waiting:
                    raw = serial_port.readline()
                    text = raw.decode("utf-8", errors="replace")
                    try:
                        parsed = parse_line(text, state)
                        if args.csi_log and isinstance(parsed, CsiSample):
                            write_csi_sample(csi_writer, parsed)
                            csi_log_file.flush()
                        if args.ble_log and isinstance(parsed, BleDevice):
                            write_ble_sample(ble_writer, text, parsed)
                            ble_log_file.flush()
                        if args.csv_log and text.lstrip().startswith("LIVE,"):
                            write_live_sample(csv_writer, text, args.people_label)
                            csv_log_file.flush()
                    except (ValueError, IndexError):
                        continue

                if next_scan is not None and time.monotonic() >= next_scan:
                    serial_port.write(b"SCAN\n")
                    next_scan = time.monotonic() + args.scan_interval

                live.update(make_dashboard(state))
                time.sleep(0.05)
    except KeyboardInterrupt:
        pass
    finally:
        resources.close()

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
