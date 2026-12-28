<p align="center">
  <img src="assets/micro-center-logo.svg" alt="Micro Center" height="54" />
</p>

<h1 align="center">espresense</h1>

<p align="center">
  See the Wi-Fi and Bluetooth devices around you, and notice when something moves in the room.
</p>

<p align="center">
  <a href="https://deepwiki.com/hsmahon/harry-esp32"><img src="assets/deepwiki-badge.svg" alt="Ask DeepWiki" height="28" /></a>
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
- `ESP32WiFiMonitor`: a shortcut for opening the board's software in the Arduino app, which needs ESP32 board package 2.0.17

## What you need

- An **ESP32 board**, such as the [Inland ESP32 with USB-C from Micro Center](https://www.microcenter.com/product/704601/inland-esp32-wroom-core-board-with-usb-c-wifi-bluetooth-dual-core-microcontroller-for-arduino)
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

**Wi-Fi focus:** press `b` to pause Bluetooth, which gives the smoothest waterfall and about 40% more Wi-Fi readings. Bluetooth distances and tracker alerts stop until you press `b` again. After a pause of more than a minute, tracker alerts start their 10 minutes over. If the board was in the middle of connecting to a device, either switch can take up to 30 seconds.

- **CSI Waterfall:** each row is a quarter of a second and each column is one slice of the Wi-Fi signal. Dark means nothing changed. Movement shows up as bands of color. It only works when the board has joined your Wi-Fi.
- **Firmware Health:** the board's temperature, memory, processor load, uptime, timing and any data it had to throw away.

The board asks your router for up to 200 readings a second. Expect fewer to arrive, because Bluetooth shares the radio. It starts slower and speeds up only while that brings in more data, and it slows down if it gets too busy or runs low on memory. Press `-` or `+` to change the limit, up to 500.

The temperature is the chip's own, not the room's. The sensor isn't calibrated, so the number can be far off. Use it to see whether the chip is warming up or cooling down. Some ESP32 chips have no working sensor, and the app says so.

After you update the app, run `pio run -t upload` again so the board matches it.

## Enroll your own Bluetooth LE devices

If a device uses resolvable private addresses (RPAs), you can enroll its
16-byte Identity Resolving Key (IRK) to keep one entry as its address rotates.
On a Bluetooth LE host you control, bond with your device and use your
Bluetooth stack's supported pairing tools to export the **peer IRK**. For
example, on a trusted Linux pairing host using BlueZ, a bonding tool can
export the remote IRK reported in the management interface's
**New Identity Resolving Key** event. The peer must distribute an IRK during
bonding. macOS, iOS, and Android don't generally expose the peer IRK in
Bluetooth settings; if your setup doesn't provide an authorized export,
leave that device unenrolled.

Create `data/irks.csv` (or `irks.csv` in your `--data-dir`) with the header
`name,irk` and one row per device:

```csv
name,irk
My sensor,0123456789abcdef0123456789abcdef
```

Replace the example with the 32 hex digits of your peer IRK. Spaces, colons
and hyphens between digits are optional. Use a unique name and key for each
device. IRKs are sensitive: keep this file private and never share or commit
it. Restart espresense after adding or removing entries.

espresense resolves RPAs locally, without sending keys to the ESP32. It
doesn't link addresses for unenrolled devices; normal Bluetooth and Wi-Fi
detection still works. To try a simulated rotation, run `espresense --mock`
and inspect **Mock enrolled phone** in the Bluetooth list.

## Record and replay

Press `r` to start recording and `r` again to stop. While recording, press `l` to label what's happening: `empty`, `still` or `moving`.

Play a recording back as if it were live, or check how often motion detection agreed with your labels:

```bash
./target/release/espresense --replay data/recordings/recording-1.esprec
./target/release/espresense --replay data/recordings/recording-1.esprec --report
```

Add `--speed 4` to play it faster. Keep each label going for at least a minute, because the report leaves out its first and last 10 seconds.

A recording takes about 1 MB a minute. **Keep it private:** it doesn't hold your Wi-Fi password, but it does hold network names, device names and addresses, and signs of when people were home. If you inspect a device while recording, it holds those details too.

## Tracker alerts

The app recognizes AirTags and other Find My tags, AirPods, Samsung SmartTags, Tile, Chipolo and Google Find Hub tags. It shows a red alert when one has been within about 25 feet for 10 minutes and its owner doesn't seem to be around. Press `t` to dismiss it.

- **It may be harmless.** A neighbor's tag, or your own while your phone is out, can set it off.
- **Tile and Chipolo don't say whether their owner is near,** so yours will set it off too.
- **It isn't a safety tool.** The board stays in one place, so it can't tell whether a tag is following you, and it can miss tags. Use your phone's built-in tracker alerts for that.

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

**Why does my board keep restarting after an upload?**
A few boards can't read their memory as fast as this software asks. Change `qio` to `dio` in `platformio.ini`, then run `pio run -t upload` again.

**Can I use this as an alarm or safety device?**
No. It's for learning and fun, and it can miss things.

---

<p align="center">
  <b>Happy Holidays 2026!</b>
</p>
