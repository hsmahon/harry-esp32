<p align="center">
  <img src="assets/micro-center-logo.svg" alt="Micro Center" height="54" />
</p>

<h1 align="center">espresense</h1>

<p align="center">
  See the Wi-Fi and Bluetooth devices around you, and notice when something moves in the room.
</p>

<p align="center">
  <a href="https://app.devin.ai/wiki/hsmahon/harry-esp32"><b>Read the Devin Wiki</b></a> for a guided tour of how it works
</p>

<p align="center">
  <img src="assets/screenshot.png" alt="The espresense app showing motion, nearby Wi-Fi and Bluetooth devices, and their distances, using made-up data" />
</p>

---

## What is this?

An ESP32 is a tiny computer, about the size of a stick of gum, that can hear Wi-Fi and Bluetooth signals. You plug it into your computer with a USB cable, and this app shows you what it hears:

- **What's nearby:** phones, watches, doorbells, TVs, routers and more.
- **Roughly how far away they are**, in feet and inches.
- **Whether something is moving.** Your body disturbs Wi-Fi signals when you walk around, and the app can pick that up. There's no camera or microphone.
- **More about a device.** Pick one to see details such as its maker, model or battery level, if it shares them.

## What's in this folder?

- `src/firmware`: the software that runs on the board
- `src/cli`: the app that runs on your computer
- `ESP32WiFiMonitor`: a shortcut for opening the board's software in the Arduino app

## What you need

- An **ESP32 board** (the common "ESP32 DevKit" kind)
- A **USB cable that carries data**. Some cables only charge.
- A computer running **Linux or macOS**
- Two free tools: [Rust](https://rustup.rs), which builds the app, and [PlatformIO](https://docs.platformio.org/en/latest/core/installation/index.html), which puts the software on the board

## Set it up

You only need to do this once. Open a terminal and run each step in order.

**1. Download the project**

```bash
git clone https://github.com/hsmahon/harry-esp32.git
cd harry-esp32
```

**2. Plug in the board and put the software on it**

```bash
pio run -t upload
```

**3. Build the app**

```bash
cargo build --release
```

> **"Permission denied" on Arch or Omarchy Linux?** Run `sudo usermod -aG uucp "$USER"`, log out, log back in, and try again.

## Start it

Replace `YOUR_WIFI_NAME` with your Wi-Fi's name. The app then asks for the password. Nothing shows as you type, which is normal.

```bash
./target/release/espresense --ssid "YOUR_WIFI_NAME"
```

**Use your 2.4 GHz Wi-Fi.** Many homes have two networks, and the board can't use the one ending in `-5G`.

Other ways to start it:

| I want to... | Run this |
| --- | --- |
| Look around without a board | `./target/release/espresense --mock` |
| Listen without joining Wi-Fi (motion is much less reliable) | `./target/release/espresense` |
| Use it on a Mac | Add `--port` and your board's name, such as `--port /dev/cu.usbserial-0001` |

Make the window as big as you can. Some charts only appear when there's room.

## See the raw signal and the board's health

Press `v` to switch to a second page, and `v` again to go back.

- **CSI Waterfall:** each row is a quarter of a second and each column is one slice of the Wi-Fi signal. Dark means nothing changed. Movement shows up as bands of color. It only works when the board has joined your Wi-Fi.
- **Firmware Health:** the board's temperature, memory, uptime, timing and any data it had to throw away.

The temperature is the chip's own, not the room's. The sensor isn't calibrated, so the number can be far off. Use it to see whether the chip is warming up or cooling down. Some ESP32 chips have no working sensor, and the app says so.

If you set up your board before this page existed, run `pio run -t upload` again to get the health readings.

## How accurate are the distances?

They're educated guesses. The app judges distance by how strong a signal is, and walls, furniture and people all weaken signals.

So each device gets a best guess (the dot) and a "Likely" range (the bar). If the app's assumptions fit your home, the real distance falls inside the range about 8 times out of 10. The range is wider for unfamiliar devices, new devices and devices farther away, and narrower once you calibrate.

Distances are measured **from the board, not from you**.

One board can't tell **which direction** a device is in, so the app doesn't guess.

Press `←` or `→` to step through every device from nearest to farthest. Then press `Enter` to look closer.

To improve them:

- **For a Bluetooth device:** put it 3 feet from the board, wait about 30 seconds, pick it in the list and press `c`. The app remembers this.
- **For Wi-Fi routers:** measure how far your router is from the board and add it when you start, such as `--router-distance 20` or `--router-distance 19ft8in`.

## Common questions

**Why isn't my device in the list?**
It may be off, out of range, on 5 GHz Wi-Fi, or not sending anything right now.

**Why do so many say "(no name)"?**
Many devices, including iPhones, hide their name for privacy. They also change their address often, so one phone can show up more than once.

**Why won't a device connect?**
It may be too far away or already connected to your phone. Move it closer, close its app and try again.

**Can I use this as an alarm or safety device?**
No. It's for learning and fun, and it can miss things.
