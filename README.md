<p align="center">
  <img src="assets/micro-center-logo.svg" alt="Micro Center" height="54" />
</p>

<h1 align="center">espresense</h1>

<p align="center">
  See the Wi-Fi and Bluetooth devices around you, and notice when something moves in the room.
</p>

---

## What is this?

An ESP32 is a tiny computer, about the size of a stick of gum, that can hear Wi-Fi and Bluetooth signals. You plug it into your computer with a USB cable, and this app shows you what it hears:

- **What's nearby:** phones, watches, doorbells, TVs, routers and more.
- **Roughly how far away they are**, in feet and inches.
- **Whether something is moving.** Your body disturbs Wi-Fi signals when you walk around, and the app can pick that up. There's no camera or microphone.
- **More about a device.** Pick one to see details such as its maker, model or battery level, if it shares them.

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

## Using it

Wi-Fi is on the left and Bluetooth is on the right.

| Press | To do this |
| --- | --- |
| `Tab` | Switch between the Wi-Fi and Bluetooth lists |
| `↑` `↓` | Pick a device |
| `Enter` | See more about it |
| `Esc` | Close the details |
| `1` `2` `3` `4` | Sort by name, type, distance or last seen. Press again to reverse |
| `f` | Show only one type of device |
| `s` | Look for Wi-Fi routers again |
| `c` | Teach the app how far away a Bluetooth device is (see below) |
| `+` `-` | Take more or fewer Wi-Fi motion readings per second |
| `j` | In the details of a device on another Wi-Fi network, join that network |
| `q` | Quit |

Only connect to devices and networks that are yours or that you have permission to use.

## What does the motion score mean?

It shows how much the signals around the board are changing, from 0 to 100. Think of a pond: 0 is still water, and a high number means lots of ripples.

| You see | It means |
| --- | --- |
| **MOTION DETECTED** | Something is moving now (the score is 25 or higher) |
| **PRESENT (STILL)** | Something moved in the last minute |
| **EMPTY / QUIET** | Nothing has moved for a minute. Someone sitting very still looks the same |
| **WAITING FOR DATA** | The board isn't sending anything. Check the cable |

It isn't a count of people, and it can be wrong. Bluetooth signals sometimes jump on their own and set it off.

## How accurate are the distances?

They're educated guesses. The app judges distance by how strong a signal is, and walls, furniture and people all weaken signals. That's why each distance comes with a "Likely" range.

Distances are measured **from the board, not from you**.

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

## What's in this folder?

- `src/firmware`: the software that runs on the board
- `src/cli`: the app that runs on your computer
- `ESP32WiFiMonitor`: a shortcut for opening the board's software in the Arduino app
