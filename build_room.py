#!/usr/bin/env python3
import csv
import json
import sys
from pathlib import Path

import numpy as np

TONES = np.r_[-26:0, 1:27]
BINS = 1024
METRES_PER_BIN = 299_792_458 / (20e6 * BINS / 64)
OFFSETS = np.arange(round(-30 / METRES_PER_BIN), round(75 / METRES_PER_BIN) + 1)
WINDOW_S = 2.0


def echo_power(tones):
    spectrum = np.zeros((len(tones), BINS), complex)
    spectrum[:, TONES % BINS] = tones * np.hanning(len(TONES) + 2)[1:-1]
    power = np.abs(np.fft.ifft(spectrum, axis=1)) ** 2
    peak = power.argmax(axis=1)
    rows = np.arange(len(power))[:, None]
    return power[rows, (peak[:, None] + OFFSETS) % BINS] / power.max(axis=1, keepdims=True)


def main():
    source = Path(sys.argv[1] if len(sys.argv) > 1 else "data/room-csi-3people.csv")
    with source.open() as f:
        rows = [r for r in csv.DictReader(f) if len(r["csi_hex"]) >= 256]
    raw = np.array([np.frombuffer(bytes.fromhex(r["csi_hex"])[:128], np.int8) for r in rows], float)
    power = echo_power((raw[:, 1::2] + 1j * raw[:, ::2])[:, TONES % 64])
    seconds = np.array([float(r["host_time"]) for r in rows])
    seconds -= seconds[0]
    window = (seconds // WINDOW_S).astype(int)
    kept = [w for w in np.unique(window) if (window == w).sum() >= 5]
    payload = {
        "source": source.name,
        "frames": len(rows),
        "seconds": round(float(seconds[-1]), 1),
        "metres": np.round(OFFSETS * METRES_PER_BIN, 2).tolist(),
        "windows": [{"t": float(w * WINDOW_S),
                     "db": np.round(10 * np.log10(power[window == w].mean(axis=0) + 1e-6), 1).tolist()}
                    for w in kept],
    }
    Path("data/room_data.js").write_text("window.RF_DATA = " + json.dumps(payload) + ";\n")
    print(f"{len(rows)} frames, {len(kept)} windows, {payload['seconds']} s")


if __name__ == "__main__":
    main()
