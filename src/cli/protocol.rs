use std::str::{FromStr, Split};

use crate::broadcast::Broadcast;
use crate::frame::Packet;

pub const SUBCARRIERS: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct Live {
    pub channel: u8,
    pub packets: u32,
    pub average_rssi: i32,
    pub max_rssi: i32,
    pub router_rssi: i32,
    pub management: u32,
    pub data: u32,
    pub control: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Csi {
    pub ms: u32,
    pub channel: u8,
    pub rssi: i32,
    pub noise_floor: i32,
    pub amplitudes: [f32; SUBCARRIERS],
    pub phases: [f32; SUBCARRIERS],
}

impl Csi {
    fn new(
        ms: u32,
        channel: u8,
        rssi: i32,
        noise_floor: i32,
        first_word_invalid: bool,
        iq: &[f32],
    ) -> Self {
        let polar = |k: usize| {
            if first_word_invalid && k < 2 {
                return (0.0, 0.0);
            }
            let (imaginary, real) = (iq[2 * k], iq[2 * k + 1]);
            (real.hypot(imaginary), imaginary.atan2(real))
        };
        Self {
            ms,
            channel,
            rssi,
            noise_floor,
            amplitudes: std::array::from_fn(|k| polar(k).0),
            phases: std::array::from_fn(|k| polar(k).1),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Queue {
    pub peak: u32,
    pub size: u32,
    pub dropped: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Workload {
    pub core_percent: [u32; 2],
    pub rate_hz: u32,
    pub limit: RateLimit,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RateLimit {
    None,
    Board,
    Air,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Health {
    pub uptime_ms: u32,
    pub temperature: f32,
    pub reset: String,
    pub cpu_mhz: u32,
    pub free_memory: u32,
    pub lowest_memory: u32,
    pub largest_block: u32,
    pub total_memory: u32,
    pub slowest_loop_ms: u32,
    pub free_stack: u32,
    pub csi_gap_us: f32,
    pub csi_jitter_us: f32,
    pub csi: Queue,
    pub bluetooth: Queue,
    pub wifi: Queue,
    pub workload: Option<Workload>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    pub rssi: i32,
    pub count: u32,
    pub spread: f32,
}

impl From<i32> for Reading {
    fn from(rssi: i32) -> Self {
        Self {
            rssi,
            count: 1,
            spread: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Advert {
    pub mac: String,
    pub reading: Reading,
    pub address_type: u8,
    pub accepts_connections: bool,
    pub broadcast: Option<Broadcast>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WifiFrame {
    pub mac: String,
    pub reading: Reading,
    pub channel: u8,
    pub sender: Sender,
    pub network: String,
    pub frames: u32,
    pub sent: u32,
    pub received: u32,
    pub standard: u8,
    pub sleepy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sender {
    Router,
    Relay,
    Client,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScannedRouter {
    pub bssid: String,
    pub channel: u8,
    pub rssi: i32,
    pub security: String,
    pub ssid: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Boot,
    Label(String),
    Connecting(String),
    Connected { ip: String, ssid: String },
    Failed(String),
    Passive,
    Bluetooth { is_paused: bool },
    Scan(usize),
    Router(ScannedRouter),
    WifiFrame(WifiFrame),
    Live(Live),
    Health(Health),
    Csi(Box<Csi>),
    Advert(Advert),
    Error(String),
    Inspection { mac: String, finding: Finding },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Finding {
    Trying(u8),
    Linked,
    Service(String),
    Characteristic { uuid: String, permissions: u8 },
    Value { uuid: String, bytes: Vec<u8> },
    Address(String),
    Port(u16),
    Detail { name: String, value: String },
    Done(String),
}

pub fn is_guard(subcarrier: usize) -> bool {
    subcarrier == 0 || (27..=37).contains(&subcarrier)
}

pub fn active_subcarriers() -> impl Iterator<Item = usize> {
    (0..SUBCARRIERS).filter(|&k| !is_guard(k))
}

pub fn read(packet: &Packet) -> Option<Message> {
    match packet {
        Packet::Text(line) => parse(line),
        Packet::Label(label) => Some(Message::Label(label.clone())),
        Packet::Frame(body) => match body.split_first()? {
            (1, rest) => read_csi(rest),
            (2, rest) => read_advert(rest),
            _ => None,
        },
    }
}

fn read_csi(body: &[u8]) -> Option<Message> {
    let (&[a, b, c, d, channel, rssi, noise_floor, first_word_invalid], measured) =
        body.split_first_chunk()?;
    if measured.len() != 2 * active_subcarriers().count() {
        return None;
    }
    let mut iq = [0.0; 2 * SUBCARRIERS];
    for (k, pair) in active_subcarriers().zip(measured.as_chunks::<2>().0) {
        iq[2 * k] = pair[0] as i8 as f32;
        iq[2 * k + 1] = pair[1] as i8 as f32;
    }
    Some(Message::Csi(Box::new(Csi::new(
        u32::from_le_bytes([a, b, c, d]),
        channel,
        rssi as i8 as i32,
        noise_floor as i8 as i32,
        first_word_invalid != 0,
        &iq,
    ))))
}

fn read_advert(body: &[u8]) -> Option<Message> {
    let (mac, rest) = body.split_first_chunk::<6>()?;
    let (&[rssi, low, high, spread, address_type, flags], payload) = rest.split_first_chunk()?;
    let count = u16::from_le_bytes([low, high]) as u32;
    (count > 0).then(|| {
        Message::Advert(Advert {
            mac: mac.iter().map(|byte| format!("{byte:02x}")).collect(),
            reading: Reading {
                rssi: rssi as i8 as i32,
                count,
                spread: spread as f32 / 4.0,
            },
            address_type,
            accepts_connections: flags & 1 != 0,
            broadcast: (flags & 2 != 0).then(|| Broadcast::parse(payload)),
        })
    })
}

pub fn parse(line: &str) -> Option<Message> {
    let (kind, rest) = line.split_once(',').unwrap_or((line, ""));
    let mut fields = rest.split(',');
    if matches!(kind, "LIVE" | "BLE" | "WDEV") {
        next::<u32>(&mut fields)?;
    }
    match kind {
        "BOOT" => Some(Message::Boot),
        "EVENT" => parse_event(rest),
        "ERROR" => Some(Message::Error(rest.into())),
        "SCAN" => Some(Message::Scan(next(&mut fields)?)),
        "LIVE" => Some(Message::Live(Live {
            channel: next(&mut fields)?,
            packets: next(&mut fields)?,
            average_rssi: next(&mut fields)?,
            max_rssi: next(&mut fields)?,
            router_rssi: next(&mut fields)?,
            management: next(&mut fields)?,
            data: next(&mut fields)?,
            control: next(&mut fields)?,
        })),
        "HEALTH" => parse_health(&mut fields)
            .filter(|health| health.free_memory <= health.total_memory && fields.next().is_none())
            .map(Message::Health),
        "CSI" => parse_csi(&mut fields),
        "BLE" => {
            let mac = mac(fields.next()?)?;
            let reading = next::<i32>(&mut fields)?.into();
            let tx_power = Some(next(&mut fields)?).filter(|&power| power != 127);
            let mut advert = Advert {
                mac,
                reading,
                address_type: next(&mut fields)?,
                accepts_connections: fields.next()? == "1",
                broadcast: Some(Broadcast {
                    tx_power,
                    vendor_id: fields.next()?.into(),
                    name: fields.next()?.trim().into(),
                    ..Broadcast::default()
                }),
            };
            advert.reading = summary(advert.reading, &mut fields)?;
            Some(Message::Advert(advert))
        }
        "WDEV" => {
            let mut frame = WifiFrame {
                mac: mac(fields.next()?)?,
                reading: next::<i32>(&mut fields)?.into(),
                channel: next(&mut fields)?,
                sender: match fields.next()? {
                    "B" | "P" => Sender::Router,
                    "D" => Sender::Relay,
                    "C" => Sender::Client,
                    _ => return None,
                },
                network: mac(fields.next()?)?,
                frames: next(&mut fields)?,
                sent: next(&mut fields)?,
                received: next(&mut fields)?,
                standard: next(&mut fields)?,
                sleepy: fields.next()? == "1",
            };
            frame.reading = summary(frame.reading, &mut fields)?;
            Some(Message::WifiFrame(frame))
        }
        "AP" => Some(Message::Router(ScannedRouter {
            bssid: mac(fields.next()?)?,
            channel: next(&mut fields)?,
            rssi: next(&mut fields)?,
            security: fields.next()?.into(),
            ssid: rest.splitn(5, ',').nth(4)?.into(),
        })),
        "TRYING" | "LINKED" | "SERVICE" | "CHAR" | "VALUE" | "HOST" | "PORT" | "INFO" | "DONE" => {
            let mac = mac(fields.next()?)?;
            let first = fields.next()?;
            let finding = match kind {
                "TRYING" => Finding::Trying(first.parse().ok()?),
                "LINKED" => Finding::Linked,
                "SERVICE" => Finding::Service(first.into()),
                "CHAR" => Finding::Characteristic {
                    uuid: first.into(),
                    permissions: next(&mut fields)?,
                },
                "VALUE" => Finding::Value {
                    uuid: first.into(),
                    bytes: hex_bytes(fields.next()?)?,
                },
                "HOST" => Finding::Address(first.into()),
                "INFO" => Finding::Detail {
                    name: first.into(),
                    value: rest.splitn(3, ',').nth(2)?.into(),
                },
                "PORT" => Finding::Port(first.parse().ok()?),
                _ => Finding::Done(rest.split_once(',')?.1.into()),
            };
            Some(Message::Inspection { mac, finding })
        }
        _ => None,
    }
}

fn hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if !hex.is_ascii() || !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

fn next<T: FromStr>(fields: &mut Split<char>) -> Option<T> {
    fields.next()?.parse().ok()
}

fn summary(reading: Reading, fields: &mut Split<char>) -> Option<Reading> {
    let Some(count) = fields.next() else {
        return Some(reading);
    };
    let (count, spread) = (count.parse().ok()?, next::<f32>(fields)?);
    (count > 0 && (0.0..=128.0).contains(&spread) && fields.next().is_none()).then_some(Reading {
        count,
        spread,
        ..reading
    })
}

fn mac(text: &str) -> Option<String> {
    let mac = text.replace(':', "").to_lowercase();
    (mac.len() == 12 && mac.bytes().all(|b| b.is_ascii_hexdigit())).then_some(mac)
}

fn parse_event(rest: &str) -> Option<Message> {
    let (event, detail) = rest.split_once(',').unwrap_or((rest, ""));
    Some(match event {
        "CONNECTING" => Message::Connecting(detail.into()),
        "CONNECTED" => {
            let (ip, ssid) = detail.split_once(',')?;
            Message::Connected {
                ip: ip.into(),
                ssid: ssid.into(),
            }
        }
        "FAILED" => Message::Failed(detail.into()),
        "PASSIVE" => Message::Passive,
        "BLUETOOTH" => Message::Bluetooth {
            is_paused: match detail {
                "ON" => false,
                "OFF" => true,
                _ => return None,
            },
        },
        _ => return None,
    })
}

fn parse_health(fields: &mut Split<char>) -> Option<Health> {
    let queue = |fields: &mut Split<char>| {
        Some(Queue {
            peak: next(fields)?,
            size: next(fields)?,
            dropped: next(fields)?,
        })
    };
    Some(Health {
        uptime_ms: next(fields)?,
        temperature: next(fields)?,
        reset: fields.next()?.into(),
        cpu_mhz: next(fields)?,
        free_memory: next(fields)?,
        lowest_memory: next(fields)?,
        largest_block: next(fields)?,
        total_memory: next(fields)?,
        slowest_loop_ms: next(fields)?,
        free_stack: next(fields)?,
        csi_gap_us: next(fields)?,
        csi_jitter_us: next(fields)?,
        csi: queue(fields)?,
        bluetooth: queue(fields)?,
        wifi: queue(fields)?,
        workload: match fields.next() {
            Some(first) => Some(Workload {
                core_percent: [first.parse().ok()?, next(fields)?],
                rate_hz: next(fields)?,
                limit: match fields.next() {
                    None | Some("0") => RateLimit::None,
                    Some("1") => RateLimit::Board,
                    Some("2") => RateLimit::Air,
                    _ => return None,
                },
            }),
            None => None,
        },
    })
}

fn parse_csi(fields: &mut Split<char>) -> Option<Message> {
    let ms = next(fields)?;
    let channel = next(fields)?;
    let rssi = next(fields)?;
    let noise_floor = next(fields)?;
    let first_word_invalid = fields.next()? == "1";
    let hex = fields.next()?;
    if hex.len() != 4 * SUBCARRIERS {
        return None;
    }
    let iq: Vec<f32> = hex_bytes(hex)?
        .into_iter()
        .map(|byte| byte as i8 as f32)
        .collect();
    Some(Message::Csi(Box::new(Csi::new(
        ms,
        channel,
        rssi,
        noise_floor,
        first_word_invalid,
        &iq,
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_csi() {
        let line = format!("CSI,42,11,-72,-95,1,{}", "fd04".repeat(64));
        let Some(Message::Csi(csi)) = parse(&line) else {
            panic!()
        };
        assert_eq!((csi.channel, csi.rssi, csi.noise_floor), (11, -72, -95));
        assert_eq!(csi.amplitudes[1], 0.0);
        assert_eq!(csi.amplitudes[2], 5.0);
        assert!((csi.phases[2] - (-3.0f32).atan2(4.0)).abs() < 1e-6);
    }

    #[test]
    fn rejects_damaged_lines() {
        for line in [
            "",
            "noise",
            "LIVE,1,2",
            "HEALTH,1000,48.9,power on,240,1,2",
            "HEALTH,5000,48.9,power on,240,90000,80000,60000,30000,12,5000,10010,850,3,32,1,2,64,0,4,64,7",
            "HEALTH,5000,48.9,power on,240,90000,80000,60000,300000,12,5000,10010,850,3,32,1,2,64,0,4,64,7,9",
            "CSI,42,11,-72,-95,0,fd04",
            "BLE,1,zz,-60,127,0,1,,",
            &format!("CSI,42,11,-72,-95,0,{}", "zz".repeat(128)),
        ] {
            assert_eq!(parse(line), None, "{line}");
        }
    }

    #[test]
    fn parses_signal_summaries_from_new_and_old_boards() {
        let reading = |line: &str| match parse(line) {
            Some(Message::Advert(advert)) => Some(advert.reading),
            Some(Message::WifiFrame(frame)) => Some(frame.reading),
            _ => None,
        };
        let summary = Reading {
            rssi: -60,
            count: 4,
            spread: 2.5,
        };
        let ble = "BLE,9,aabbcc112233,-60,127,1,1,004c,Phone";
        let wifi = "WDEV,1,20c047aabbcc,-60,11,B,20c047aabbcc,3,900,0,0,0";
        for line in [ble, wifi] {
            assert_eq!(reading(line), Some((-60).into()));
            assert_eq!(reading(&format!("{line},4,2.5")), Some(summary));
            for damage in [",4", ",0,2.5", ",4,NaN", ",4,-1", ",4,2.5,7", ",x,2.5"] {
                assert_eq!(reading(&format!("{line}{damage}")), None, "{damage}");
            }
        }
    }

    #[test]
    fn reads_compact_csi_like_the_text_form() {
        let iq: Vec<u8> = (0..128).map(|i| (i * 37 % 251) as u8).collect();
        let mut body = vec![1, 42, 0, 0, 0, 11, -72i8 as u8, -95i8 as u8, 1];
        active_subcarriers().for_each(|k| body.extend(&iq[2 * k..2 * k + 2]));
        let hex: String = iq.iter().map(|byte| format!("{byte:02x}")).collect();
        let (Some(Message::Csi(compact)), Some(Message::Csi(text))) = (
            read(&Packet::Frame(body.clone())),
            parse(&format!("CSI,42,11,-72,-95,1,{hex}")),
        ) else {
            panic!()
        };
        assert_eq!(
            (compact.ms, compact.rssi, compact.noise_floor),
            (42, -72, -95)
        );
        for k in active_subcarriers() {
            assert_eq!(compact.amplitudes[k], text.amplitudes[k]);
            assert_eq!(compact.phases[k], text.phases[k]);
        }
        body.pop();
        assert_eq!(read(&Packet::Frame(body)), None);
    }

    #[test]
    fn reads_compact_adverts() {
        let head = [
            2,
            0xaa,
            0xbb,
            0xcc,
            0x11,
            0x22,
            0x33,
            -60i8 as u8,
            4,
            0,
            10,
            1,
        ];
        let read = |rest: &[u8]| read(&Packet::Frame([&head[..], rest].concat()));
        let Some(Message::Advert(advert)) = read(&[3, 3, 0x09, b'H', b'i']) else {
            panic!()
        };
        assert_eq!(advert.mac, "aabbcc112233");
        assert_eq!(
            advert.reading,
            Reading {
                rssi: -60,
                count: 4,
                spread: 2.5
            }
        );
        assert_eq!(advert.broadcast.unwrap().name, "Hi");
        let Some(Message::Advert(unchanged)) = read(&[1]) else {
            panic!()
        };
        assert_eq!(unchanged.broadcast, None);
        assert_eq!(read(&[]), None);
    }

    #[test]
    fn parses_health() {
        let line = "HEALTH,5000,48.9,power on,240,90000,80000,60000,300000,12,5000,10010,850,3,32,1,2,64,0,4,64,7";
        let Some(Message::Health(health)) = parse(line) else {
            panic!()
        };
        assert_eq!((health.uptime_ms, health.temperature), (5000, 48.9));
        assert_eq!((health.reset.as_str(), health.cpu_mhz), ("power on", 240));
        assert_eq!((health.csi_gap_us, health.csi_jitter_us), (10010.0, 850.0));
        let dropped = [&health.csi, &health.bluetooth, &health.wifi].map(|q| q.dropped);
        assert_eq!(dropped, [1, 0, 7]);
        assert_eq!(health.workload, None);
        let Some(Message::Health(health)) = parse(&format!("{line},35,12,150")) else {
            panic!()
        };
        let workload = Workload {
            core_percent: [35, 12],
            rate_hz: 150,
            limit: RateLimit::None,
        };
        assert_eq!(health.workload, Some(workload));
        assert_eq!(parse(&format!("{line},35,12,150,3")), None);
    }

    #[test]
    fn parses_devices_and_routers() {
        let Some(Message::Advert(advert)) = parse("BLE,9,aabbcc112233,-60,127,1,1,004c,Phone")
        else {
            panic!()
        };
        let broadcast = advert.broadcast.unwrap();
        assert_eq!(
            (
                broadcast.tx_power,
                broadcast.vendor_id.as_str(),
                broadcast.name.as_str()
            ),
            (None, "004c", "Phone")
        );
        let Some(Message::Router(router)) = parse("AP,20:C0:47:AA:BB:CC,11,-72,WPA2,Bob, Home ")
        else {
            panic!()
        };
        assert_eq!(
            (router.bssid.as_str(), router.ssid.as_str()),
            ("20c047aabbcc", "Bob, Home ")
        );
    }

    #[test]
    fn parses_inspection_results() {
        let finding = |line: &str| match parse(line) {
            Some(Message::Inspection { finding, .. }) => finding,
            other => panic!("{other:?}"),
        };
        assert_eq!(finding("LINKED,aabbcc112233,"), Finding::Linked);
        assert_eq!(
            finding("VALUE,aabbcc112233,2a19,57"),
            Finding::Value {
                uuid: "2a19".into(),
                bytes: vec![0x57]
            }
        );
        assert_eq!(
            finding("INFO,aabbcc112233,Called,Den, upstairs"),
            Finding::Detail {
                name: "Called".into(),
                value: "Den, upstairs".into()
            }
        );
        assert_eq!(finding("PORT,aabbcc112233,80"), Finding::Port(80));
        assert_eq!(
            finding("DONE,aabbcc112233,busy, try again"),
            Finding::Done("busy, try again".into())
        );
    }

    #[test]
    fn guard_subcarriers_leave_52_active() {
        assert_eq!(active_subcarriers().count(), 52);
    }
}
