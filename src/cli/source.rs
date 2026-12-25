use rand::Rng;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::frame::{Packet, Splitter};
use crate::irk::generate_rpa;
use crate::recording::Recording;

pub const BAUD: u32 = 921_600;
pub const MOCK_IRK: [u8; 16] = [0x42; 16];

pub struct Source {
    pub name: String,
    pub lines: Receiver<Packet>,
    pub commands: Sender<String>,
}

pub fn serial(port: &str) -> io::Result<Source> {
    let mut writer = serialport::new(port, BAUD)
        .timeout(Duration::from_millis(100))
        .open()
        .map_err(|error| io::Error::other(format!("cannot open {port}: {error}")))?;
    let mut reader = writer.try_clone()?;
    let (line_tx, lines) = channel();
    let (commands, command_rx) = channel::<String>();

    thread::spawn(move || {
        for command in command_rx {
            if writer.write_all(format!("{command}\n").as_bytes()).is_err() {
                break;
            }
        }
    });
    thread::spawn(move || {
        let mut splitter = Splitter::default();
        let mut buffer = [0; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(size) => {
                    let mut packets = splitter.push(&buffer[..size]).into_iter();
                    if packets.any(|packet| line_tx.send(packet).is_err()) {
                        break;
                    }
                }
                Err(error) if error.kind() == ErrorKind::TimedOut => {}
                Err(error) => {
                    let _ = line_tx.send(format!("ERROR,serial connection lost: {error}").into());
                    break;
                }
            }
        }
    });
    Ok(Source {
        name: port.into(),
        lines,
        commands,
    })
}

pub fn recorded(name: &str, recording: Recording, speed: f64) -> Source {
    let (line_tx, lines) = channel();
    let (commands, _) = channel();
    thread::spawn(move || {
        let started = Instant::now();
        for (time, packet) in recording {
            let due = Duration::from_secs_f64(time / speed);
            thread::sleep(due.saturating_sub(started.elapsed()));
            if line_tx.send(packet).is_err() {
                break;
            }
        }
    });
    Source {
        name: name.into(),
        lines,
        commands,
    }
}

fn mock_reply(command: &str) -> Vec<String> {
    let mut words = command.split([' ', '\t']);
    match (words.next(), words.next(), words.next()) {
        (Some("INSPECT"), Some("BLE"), Some(mac)) => [
            ("TRYING", "1"),
            ("LINKED", ""),
            ("SERVICE", "180a"),
            ("CHAR", "2a24,2"),
            ("SERVICE", "180f"),
            ("CHAR", "2a19,18"),
            ("VALUE", "2a24,4d6f636b2031"),
            ("VALUE", "2a19,57"),
            ("DONE", "ok"),
        ]
        .map(|(kind, detail)| format!("{kind},{mac},{detail}"))
        .to_vec(),
        (Some("INSPECT"), Some("WIFI"), Some(mac)) => [
            ("HOST", "192.168.1.20"),
            ("INFO", "Called,Mock device"),
            ("PORT", "80"),
            ("DONE", "ok"),
        ]
        .map(|(kind, detail)| format!("{kind},{mac},{detail}"))
        .to_vec(),
        (Some("BLE"), Some(state), _) => vec![format!("EVENT,BLUETOOTH,{state}")],
        (Some("WIFI"), ..) => {
            let ssid = command.split('\t').nth(1).unwrap_or_default();
            vec![format!("EVENT,CONNECTED,192.168.1.42,{ssid}")]
        }
        _ => Vec::new(),
    }
}

pub fn mock() -> Source {
    let (line_tx, lines) = channel();
    let (commands, command_rx) = channel::<String>();
    thread::spawn(move || {
        let mut rng = rand::thread_rng();
        let setup = [
            "EVENT,CONNECTED,192.168.1.42,Mock Network",
            "SCAN,3",
            "AP,20:C0:47:00:00:01,11,-58,WPA2,Mock Network",
            "AP,54:07:7D:00:00:02,3,-76,WPA2/3,Neighbor",
            "AP,00:11:22:00:00:03,6,-84,OPEN,",
        ];
        for line in setup {
            let _ = line_tx.send(line.into());
        }
        let mut hears_bluetooth = true;
        for step in 0u32.. {
            for reply in command_rx
                .try_iter()
                .inspect(|command| match command.as_str() {
                    "BLE OFF" => hears_bluetooth = false,
                    "BLE ON" => hears_bluetooth = true,
                    _ => {}
                })
                .flat_map(|command| mock_reply(&command))
            {
                let _ = line_tx.send(reply.into());
            }
            let ms = step * 20;
            let moving = ms % 20_000 > 12_000;
            let wobble = if moving {
                9.0 * (ms as f32 / 260.0).sin()
            } else {
                0.0
            };
            let mut lines = Vec::new();
            let iq: String = (0..64)
                .map(|k| {
                    let guard = k == 0 || (27..=37).contains(&k);
                    let shape =
                        30.0 + 12.0 * (k as f32 / 9.0).sin() + wobble * (k as f32 / 20.0).cos();
                    let amplitude = if guard {
                        1.0
                    } else {
                        shape + rng.gen_range(-0.5..0.5)
                    };
                    let (imaginary, real) = (k as f32 / 8.0).sin_cos();
                    format!(
                        "{:02x}{:02x}",
                        (amplitude * imaginary) as i8,
                        (amplitude * real) as i8
                    )
                })
                .collect();
            lines.push(format!("CSI,{ms},11,-58,-95,0,{iq}"));
            if step % 5 == 0 {
                let (management, data) = (rng.gen_range(2..5), rng.gen_range(4..8));
                let packets = management + data + 1;
                lines.push(format!(
                    "LIVE,{ms},11,{packets},-66,-52,-58,{management},{data},1"
                ));
            }
            if step % 50 == 0 {
                let temperature = 48.0 + 2.0 * (ms as f32 / 15_000.0).sin();
                let free = rng.gen_range(88_000..92_000);
                let (loop_ms, jitter) = (rng.gen_range(4..14), rng.gen_range(600..1400));
                let peaks = [(); 3].map(|_| rng.gen_range(1..6));
                lines.push(format!(
                    "HEALTH,{ms},{temperature:.1},power on,240,{free},81000,63000,290000,{loop_ms},5200,20000,{jitter},{},32,0,{},64,0,{},64,0,{},{},50",
                    peaks[0], peaks[1], peaks[2], rng.gen_range(25..35), rng.gen_range(8..14)
                ));
            }
            if hears_bluetooth && step % 15 == 0 {
                let mut advert = |mac: &str, level: i32, swing: i32, rest: &str| {
                    let rssi = level + rng.gen_range(-swing..=swing);
                    lines.push(format!("BLE,{ms},{mac},{rssi},127,{rest}"));
                };
                advert(
                    "aabbcc112233",
                    -60,
                    if moving { 7 } else { 1 },
                    "1,1,004c,Phone",
                );
                advert("ddeeff112233", -74, 1, "0,0,0075,Television");
                advert("112233445566", -86, 1, "1,1,,");
                let [_, high, middle, low] = (ms / 6_000 + 1).to_be_bytes();
                let mac = generate_rpa(&MOCK_IRK, [high, middle, low]);
                advert(&mac, -68, 2, "1,1,004c,");
            }
            if step % 25 == 0 {
                lines.push(format!(
                    "WDEV,{ms},20c047000001,{},11,B,20c047000001,3,900,0,0,0",
                    rng.gen_range(-60..-56)
                ));
                lines.push(format!(
                    "WDEV,{ms},649a63000004,{},11,C,20c047000001,4,5200,800,1,1",
                    rng.gen_range(-64..-60)
                ));
                lines.push(format!(
                    "WDEV,{ms},54077d000002,{},3,B,54077d000002,3,900,0,0,0",
                    rng.gen_range(-78..-74)
                ));
            }
            let mut packets: Vec<Packet> = lines.into_iter().map(Packet::from).collect();
            if hears_bluetooth && step % 100 == 0 {
                let mut airtag = vec![2, 0xd2, 0x5a, 0x7a, 0x67, 0x00, 0x05];
                airtag.extend([rng.gen_range(-72i8..-69) as u8, 1, 0, 0, 1, 2]);
                airtag.extend([0x1e, 0xff, 0x4c, 0, 0x12, 0x19, 0x10]);
                airtag.extend([0x33; 24]);
                packets.push(Packet::Frame(airtag));
            }
            if packets
                .into_iter()
                .any(|packet| line_tx.send(packet).is_err())
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
    Source {
        name: "mock data".into(),
        lines,
        commands,
    }
}
