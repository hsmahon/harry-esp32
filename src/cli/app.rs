use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::broadcast::{Owner, Tracker};
use crate::frame::Packet;
use crate::irk::{read_irks, EnrolledDevice, IrkRegistry};
use crate::protocol::{
    read, Advert, Csi, Finding, Health, Live, Message, Reading, ScannedRouter, Sender, WifiFrame,
};
use crate::recording::{Recorder, Replay, LABELS, STEP};
use crate::services;
use crate::signal::{self, Estimate, MotionSensor, RangeModel, Rssi, Waterfall};
use crate::source::Source;
use crate::vendors;
use crate::view::{Entry, View};

pub const DEVICE_TIMEOUT: f64 = 60.0;
const NAMED_DEVICE_TIMEOUT: f64 = 300.0;
const BLUETOOTH_PAUSE_LIMIT: f64 = 110.0;
const WIFI_TIMEOUT: f64 = 300.0;
pub const TRAFFIC_HISTORY: f64 = 60.0;
const BLUETOOTH_PATH_LOSS: f32 = 2.6;
const WIFI_PATH_LOSS: f32 = 3.0;
const ROUTER_LEVEL_AT_1M: f32 = -38.0;
const CLIENT_LEVEL_AT_1M: f32 = -45.0;
const CALIBRATION_SAMPLES: usize = 20;
const BLUETOOTH_CALIBRATION_SAMPLES: usize = 8;
const CALIBRATION_FILE: &str = "calibration.csv";
const LIVE_HISTORY: f64 = 30.0;
const CSI_HISTORY: f64 = 5.0;
const HEALTH_HISTORY: f64 = 60.0;
const SERIAL_WINDOW: f64 = 5.0;
const STUCK_TEMPERATURE: f32 = 53.3;
pub const TEMPERATURE_CHECKS: usize = 3;
const CYCLE_PAUSE: f64 = 5.0;
const DEFAULT_RATE: u16 = 200;
const MAX_RATE: u16 = 500;
const TRACKER_STAY: f64 = 600.0;
const TRACKER_GRACE: f64 = 60.0;
const FOCUS_RECOVERY: f64 = 20.0;
const FOCUS_REPLY: f64 = 5.0;
const OLD_FIRMWARE_RATE: u32 = 100;
pub const DEFAULT_SENSITIVITY: u8 = 5;
const DATA_TIMEOUT: f64 = 3.0;
pub const PRESENCE_HOLD: f64 = 60.0;
pub const MOTION_THRESHOLD: u8 = 25;
pub const SMALL_THRESHOLD: u8 = 15;
const CSI_WEIGHT: f32 = 0.65;
const BLUETOOTH_WEIGHT: f32 = 0.35;
pub const METERS_PER_FOOT: f32 = 0.3048;
pub const ROOM_FEET: f32 = 25.0;
const CALIBRATION_FEET: f32 = 3.0;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Zone {
    Immediate,
    Near,
    Room,
    Far,
}

impl Zone {
    pub const ALL: [Zone; 4] = [Zone::Immediate, Zone::Near, Zone::Room, Zone::Far];

    fn at(distance: f32) -> Self {
        match distance / METERS_PER_FOOT {
            feet if feet < 3.0 => Zone::Immediate,
            feet if feet < 10.0 => Zone::Near,
            feet if feet < ROOM_FEET => Zone::Room,
            _ => Zone::Far,
        }
    }
}

pub struct Device {
    pub mac: String,
    pub name: String,
    pub enrolled_as: Option<String>,
    pub previous_macs: Vec<String>,
    pub vendor_id: String,
    pub services: Vec<String>,
    pub category: Option<&'static str>,
    pub tracker: Option<Tracker>,
    pub rssi: Rssi,
    pub estimate: Estimate,
    pub is_calibrated: bool,
    pub tx_power: Option<i32>,
    pub address_type: u8,
    pub accepts_connections: bool,
    level: f32,
    tracker_heard: f64,
    pub alone_since: Option<f64>,
    alone_heard: f64,
    first_seen: f64,
    jump: f32,
}

impl Device {
    fn locate(&mut self, calibrated: &HashMap<String, f32>) {
        let measured = calibrated.get(self.calibration_key()).copied();
        self.is_calibrated = measured.is_some();
        let expected = match self.tx_power {
            _ if self.is_wearable() => -72.0,
            Some(power @ -100..=-30) => power as f32,
            Some(power @ -20..=20) => (power as f32 - 69.0).clamp(-68.0, -48.0),
            _ => -59.0,
        };
        let reference_error = match self.tx_power {
            _ if self.is_calibrated => 2.0,
            _ if self.is_wearable() => 5.0,
            Some(-100..=-30) => 3.0,
            _ => 5.0,
        };
        let model = RangeModel {
            level_at_1m: measured.unwrap_or(expected),
            reference_error,
            path_loss: BLUETOOTH_PATH_LOSS,
            measured_distance: None,
        };
        self.estimate = model.estimate(self.rssi.unobstructed(), self.rssi.steady.error());
    }

    fn forget_silent_tracker(&mut self, now: f64, bluetooth_resumed: f64) {
        if now - self.alone_heard.max(bluetooth_resumed) > TRACKER_GRACE {
            self.alone_since = None;
        }
    }

    fn watch_tracker(&mut self, now: f64) {
        let is_alone = self.tracker.is_some_and(|t| t.owner != Owner::Near);
        if is_alone && self.zone() != Zone::Far {
            self.alone_since.get_or_insert(now);
            self.alone_heard = now;
        } else if !is_alone {
            self.alone_since = None;
        }
    }

    fn calibration_key(&self) -> &str {
        self.enrolled_as
            .as_deref()
            .or_else(|| {
                [&self.name, &self.vendor_id]
                    .into_iter()
                    .map(String::as_str)
                    .find(|key| !key.is_empty())
            })
            .unwrap_or(&self.mac)
    }

    fn is_wearable(&self) -> bool {
        matches!(
            self.vendor(),
            Some("WHOOP" | "Oura" | "Fitbit" | "Garmin" | "Anhui Huami/Amazfit")
        )
    }

    pub fn vendor(&self) -> Option<&'static str> {
        if self.name.starts_with("WHOOP") {
            return Some("WHOOP");
        }
        vendors::bluetooth(&self.vendor_id)
    }

    pub fn kind(&self) -> &'static str {
        self.tracker
            .map(|tracker| tracker.kind)
            .or_else(|| self.vendor())
            .or(self.category)
            .unwrap_or("Unknown")
    }

    pub fn mac_address(&self) -> String {
        let pairs: Vec<&str> = (0..self.mac.len())
            .step_by(2)
            .map(|i| &self.mac[i..i + 2])
            .collect();
        pairs.join(":").to_uppercase()
    }

    fn sort_name(&self) -> String {
        if self.name.is_empty() {
            format!("\u{ffff}{}", self.mac)
        } else {
            self.name.clone()
        }
    }

    pub fn label(&self) -> String {
        match (self.name.is_empty(), self.vendor()) {
            (false, Some(vendor)) => format!("{} · {vendor}", self.name),
            (false, None) => self.name.clone(),
            (true, Some(vendor)) => format!("{vendor} {}", self.mac),
            (true, None) => self.mac.clone(),
        }
    }

    pub fn zone(&self) -> Zone {
        Zone::at(self.estimate.distance)
    }
}

pub struct WifiDevice {
    pub mac: String,
    pub is_router: bool,
    pub ssid: Option<String>,
    pub network: String,
    pub security: String,
    pub channel: u8,
    pub rssi: Rssi,
    pub estimate: Estimate,
    pub first_seen: f64,
    pub traffic: Traffic,
}

#[derive(Default)]
pub struct Traffic {
    recent: VecDeque<(f64, u32, u32, u32)>,
    pub sent: u64,
    pub received: u64,
    pub is_80211n: bool,
    pub sleeps: bool,
}

impl Traffic {
    fn add(&mut self, now: f64, frame: &WifiFrame) {
        self.recent
            .push_back((now, frame.frames, frame.sent, frame.received));
        self.recent
            .retain(|(time, ..)| now - time <= TRAFFIC_HISTORY);
        self.sent += frame.sent as u64;
        self.received += frame.received as u64;
        self.is_80211n |= frame.standard > 0;
        self.sleeps |= frame.sleepy;
    }

    pub fn per_second(&self, now: f64, seconds: f64) -> (f64, f64, f64) {
        let recent = self
            .recent
            .iter()
            .filter(|(time, ..)| now - time <= seconds);
        let (frames, sent, received) = recent.fold((0, 0, 0), |sum, (_, f, s, r)| {
            (sum.0 + f, sum.1 + s, sum.2 + r)
        });
        (
            frames as f64 / seconds,
            sent as f64 / seconds,
            received as f64 / seconds,
        )
    }

    pub fn history(&self, now: f64, bars: usize) -> Vec<f32> {
        let mut history = vec![0.0; bars.max(1)];
        for (time, _, sent, received) in &self.recent {
            let age = ((now - time) / TRAFFIC_HISTORY * bars as f64) as usize;
            let last = history.len() - 1;
            history[last - age.min(last)] += (sent + received) as f32;
        }
        history
    }
}

impl WifiDevice {
    pub fn kind(&self) -> &'static str {
        if self.is_router {
            "router"
        } else {
            "device"
        }
    }

    fn locate(&mut self, router_offset: Option<f32>, measured_distance: Option<f32>) {
        let (level_at_1m, reference_error) = match (self.is_router, router_offset) {
            (true, Some(offset)) => (ROUTER_LEVEL_AT_1M + offset, 3.0),
            (true, None) => (ROUTER_LEVEL_AT_1M, 5.0),
            (false, _) => (CLIENT_LEVEL_AT_1M, 6.0),
        };
        let model = RangeModel {
            level_at_1m,
            reference_error,
            path_loss: WIFI_PATH_LOSS,
            measured_distance,
        };
        self.estimate = model.estimate(self.rssi.steady.level, self.rssi.steady.error());
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Status {
    Motion,
    Small,
    Present,
    Quiet,
    #[default]
    Waiting,
}

#[derive(Default)]
pub struct Presence {
    pub status: Status,
    pub fused: u8,
    pub csi: u8,
    pub traffic: u8,
    pub bluetooth: u8,
    pub has_csi: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ActiveTable {
    Wifi,
    Bluetooth,
}

#[derive(Default)]
pub struct Service {
    pub uuid: String,
    pub characteristics: Vec<(String, u8)>,
}

pub struct Inspection {
    pub mac: String,
    target_mac: String,
    pub table: ActiveTable,
    pub status: String,
    pub is_running: bool,
    pub joinable: Option<String>,
    pub address: Option<String>,
    pub ports: Vec<u16>,
    pub services: Vec<Service>,
    pub values: Vec<(String, Vec<u8>)>,
    pub details: Vec<(String, String)>,
    pub scroll: Cell<u16>,
}

pub struct App {
    source: Source,
    calibrated: HashMap<String, f32>,
    irks: IrkRegistry,
    router_distance: Option<f32>,
    router_offset: Option<f32>,
    measured_router: Option<String>,
    cycle: Vec<(ActiveTable, String)>,
    cycled_at: f64,
    connecting: Option<(String, f64)>,
    bluetooth_resumed: f64,
    wifi: Option<(String, String)>,
    data_dir: PathBuf,
    started: Instant,
    pub replay: Option<Replay>,
    pub recorder: Option<Recorder>,
    pub label: Option<String>,
    smoothed_motion: f32,
    pub last_motion: Option<f64>,
    motion_updated: f64,
    pub sensor: MotionSensor,
    pub sensitivity: u8,
    unique_devices: HashSet<String>,
    dismissed_trackers: HashSet<String>,
    devices: HashMap<String, Device>,
    wifi_devices: HashMap<String, WifiDevice>,
    pub now: f64,
    pub rate_hz: u16,
    pub link: String,
    pub ip: Option<String>,
    pub notice: String,
    pub live: VecDeque<(f64, Live)>,
    pub csi: VecDeque<(f64, Csi)>,
    pub waterfall: Waterfall,
    pub health: VecDeque<(f64, Health)>,
    serial_bytes: VecDeque<(f64, usize)>,
    pub has_temperature: bool,
    pub unreadable_lines: u32,
    pub show_signals: bool,
    wants_focus: bool,
    pub bluetooth_paused: bool,
    focus_asked: Option<f64>,
    focus_ended: f64,
    pub energy: VecDeque<f32>,
    pub adverts: VecDeque<f64>,
    pub total_packets: u64,
    pub peak_packets: u32,
    pub presence: Presence,
    pub motion_history: VecDeque<(f64, u8, bool)>,
    pub scanned_at: Option<f64>,
    pub active: ActiveTable,
    pub wifi_view: View,
    pub bluetooth_view: View,
    pub inspection: Option<Inspection>,
    pub password: Option<String>,
    pub network_name: Option<String>,
}

impl App {
    pub fn new(
        source: Source,
        wifi: Option<(String, String)>,
        data_dir: PathBuf,
        router_distance: Option<f32>,
    ) -> Self {
        let app = Self {
            notice: format!("Waiting for {}", source.name),
            source,
            calibrated: read_calibration(&data_dir),
            irks: read_irks(&data_dir),
            router_distance,
            router_offset: None,
            measured_router: None,
            cycle: Vec::new(),
            cycled_at: 0.0,
            connecting: None,
            bluetooth_resumed: 0.0,
            wifi,
            data_dir,
            started: Instant::now(),
            replay: None,
            recorder: None,
            label: None,
            smoothed_motion: 0.0,
            last_motion: None,
            motion_updated: 0.0,
            sensor: MotionSensor::default(),
            sensitivity: DEFAULT_SENSITIVITY,
            unique_devices: HashSet::new(),
            dismissed_trackers: HashSet::new(),
            devices: HashMap::new(),
            wifi_devices: HashMap::new(),
            now: 0.0,
            rate_hz: DEFAULT_RATE,
            link: "waiting".into(),
            ip: None,
            live: VecDeque::new(),
            csi: VecDeque::new(),
            waterfall: Waterfall::default(),
            health: VecDeque::new(),
            serial_bytes: VecDeque::new(),
            has_temperature: false,
            unreadable_lines: 0,
            show_signals: false,
            wants_focus: false,
            bluetooth_paused: false,
            focus_asked: None,
            focus_ended: f64::MIN,
            energy: VecDeque::new(),
            adverts: VecDeque::new(),
            total_packets: 0,
            peak_packets: 0,
            presence: Presence::default(),
            motion_history: VecDeque::new(),
            scanned_at: None,
            active: ActiveTable::Wifi,
            wifi_view: View::default(),
            bluetooth_view: View::default(),
            inspection: None,
            password: None,
            network_name: None,
        };
        app.configure_board();
        app
    }

    pub fn enroll(&mut self, device: EnrolledDevice) {
        self.irks.enroll(device);
    }

    fn send(&self, command: String) {
        let _ = self.source.commands.send(command);
    }

    fn configure_board(&self) {
        self.send(format!("RATE {}", self.rate_hz));
        self.send_focus();
        self.send("SCAN".into());
        self.send(match &self.wifi {
            Some((ssid, password)) => format!("WIFI\t{ssid}\t{password}"),
            None => "PASSIVE".into(),
        });
    }

    fn send_focus(&self) {
        let state = if self.wants_focus { "OFF" } else { "ON" };
        self.send(format!("BLE {state}"));
    }

    pub fn toggle_focus(&mut self) {
        if self.is_replay() {
            return;
        }
        self.wants_focus = !self.wants_focus;
        self.focus_asked = Some(self.now);
        self.notice = if self.wants_focus {
            "Asking the board to pause Bluetooth"
        } else {
            "Asking the board to resume Bluetooth"
        }
        .into();
        self.send_focus();
    }

    pub fn scan(&mut self) {
        if !self.is_replay() {
            self.send("SCAN".into());
        }
    }

    pub fn change_rate(&mut self, delta: i16) {
        if self.is_replay() {
            return;
        }
        self.rate_hz = self
            .rate_hz
            .saturating_add_signed(delta)
            .clamp(10, MAX_RATE);
        self.send(format!("RATE {}", self.rate_hz));
        self.notice = format!("CSI limit: {} a second", self.rate_hz);
    }

    pub fn ssid(&self) -> Option<&str> {
        self.wifi.as_ref().map(|(ssid, _)| ssid.as_str())
    }

    pub fn update(&mut self) {
        let elapsed = self.started.elapsed().as_secs_f64();
        if let Some(mut replay) = self.replay.take() {
            let mut steps = Vec::new();
            while replay.now + STEP <= elapsed * replay.speed {
                let packets = replay.next_step();
                steps.push((replay.now, packets));
            }
            self.replay = Some(replay);
            steps
                .into_iter()
                .for_each(|(now, packets)| self.step(now, packets));
            return;
        }
        let packets = self.source.lines.try_iter().collect();
        self.step(elapsed, packets);
    }

    pub fn step(&mut self, now: f64, packets: Vec<Packet>) {
        self.now = now;
        self.waterfall.advance(self.now);
        let mut bytes = 0;
        for packet in packets {
            bytes += packet.wire_size();
            self.record(&packet);
            match read(&packet) {
                Some(message) => self.handle(message),
                None => self.unreadable_lines += 1,
            }
        }
        self.serial_bytes.push_back((self.now, bytes));
        self.refresh();
    }

    fn record(&mut self, packet: &Packet) {
        let Some(recorder) = &mut self.recorder else {
            return;
        };
        if let Err(error) = recorder.write(self.now, packet) {
            self.notice = format!("Recording stopped: {error}");
            self.recorder = None;
            self.label = None;
        }
    }

    pub fn toggle_recording(&mut self) {
        if let Some(recorder) = self.recorder.take() {
            self.label = None;
            self.notice = match recorder.finish() {
                Ok(path) => format!("Saved {}", path.display()),
                Err(error) => format!("Could not finish the recording: {error}"),
            };
            return;
        }
        if self.is_replay() {
            return;
        }
        match Recorder::create(&self.data_dir, self.now) {
            Ok(recorder) => {
                self.recorder = Some(recorder);
                self.notice = "Press l to label what is happening".into();
                for line in self.known_state() {
                    self.record(&line.into());
                }
            }
            Err(error) => self.notice = format!("Could not start recording: {error}"),
        }
    }

    fn known_state(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let ssid = self.ssid().unwrap_or_default();
        lines.extend(match (self.link.as_str(), &self.ip) {
            ("connected", Some(ip)) => Some(format!("EVENT,CONNECTED,{ip},{ssid}")),
            ("connecting", _) => Some(format!("EVENT,CONNECTING,{ssid}")),
            ("disconnected", _) => Some("EVENT,FAILED,not connected".into()),
            ("passive", _) => Some("EVENT,PASSIVE".into()),
            _ => None,
        });
        if self.bluetooth_paused {
            lines.push("EVENT,BLUETOOTH,OFF".into());
        }
        lines.extend(self.routers().into_iter().filter_map(|router| {
            let ssid = router.ssid.as_ref()?;
            Some(format!(
                "AP,{},{},{:.0},{},{ssid}",
                router.mac, router.channel, router.rssi.steady.level, router.security
            ))
        }));
        lines
    }

    fn is_replay(&mut self) -> bool {
        if self.replay.is_some() {
            self.notice = "That key only works with a live board".into();
        }
        self.replay.is_some()
    }

    pub fn next_label(&mut self) {
        if self.is_replay() {
            return;
        }
        if self.recorder.is_none() {
            self.notice = "Press r to start recording first".into();
            return;
        }
        let next = self
            .label
            .as_ref()
            .and_then(|label| LABELS.iter().position(|known| known == label))
            .map_or(0, |index| (index + 1) % LABELS.len());
        self.label = Some(LABELS[next].into());
        self.record(&Packet::Label(LABELS[next].into()));
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::Label(label) => self.label = Some(label),
            Message::Boot => {
                self.connecting = None;
                if let Some(inspection) = self.inspection.as_mut().filter(|i| i.is_running) {
                    inspection.is_running = false;
                    inspection.status = "The ESP32 restarted. Press Enter to try again".into();
                }
                self.notice = "ESP32 started".into();
                self.health.clear();
                self.has_temperature = false;
                self.unreadable_lines = 0;
                if self.bluetooth_paused {
                    self.focus_ended = self.now;
                }
                self.bluetooth_paused = false;
                self.focus_asked = self.focus_asked.map(|_| self.now);
                self.configure_board();
            }
            Message::Connecting(ssid) => {
                self.link = "connecting".into();
                self.waterfall.clear();
                self.ip = None;
                self.notice = format!("Connecting to {ssid}");
            }
            Message::Connected { ip, ssid } => {
                self.link = "connected".into();
                self.ip = Some(ip);
                if self.replay.is_some() {
                    self.wifi = Some((ssid.clone(), String::new()));
                }
                self.notice = format!("Connected to {ssid}");
            }
            Message::Failed(reason) => {
                self.link = "disconnected".into();
                self.ip = None;
                self.notice = format!("Wi-Fi: {reason}, retrying");
            }
            Message::Passive => {
                self.link = "passive".into();
                self.ip = None;
                self.notice = "Listening without joining a network".into();
            }
            Message::Bluetooth { is_paused } => {
                if is_paused == self.wants_focus {
                    self.focus_asked = None;
                } else if self.focus_asked.is_none() {
                    self.wants_focus = is_paused;
                }
                if self.bluetooth_paused && !is_paused {
                    self.focus_ended = self.now;
                    self.notice = "Bluetooth is listening again".into();
                } else if !self.bluetooth_paused && is_paused {
                    self.notice = "Bluetooth distances and tracker alerts are off".into();
                }
                self.bluetooth_paused = is_paused;
            }
            Message::Error(error) => self.notice = format!("ESP32 error: {error}"),
            Message::Scan(count) => {
                self.scanned_at = Some(self.now);
                self.notice = format!("Scan found {count} networks");
            }
            Message::Router(router) => self.on_scanned_router(router),
            Message::WifiFrame(frame) => self.on_wifi_frame(frame),
            Message::Live(live) => {
                self.total_packets += live.packets as u64;
                self.peak_packets = self.peak_packets.max(live.packets * 10);
                self.live.push_back((self.now, live));
            }
            Message::Health(health) => {
                self.health.push_back((self.now, health));
                let recent = self.health.iter().rev().take(TEMPERATURE_CHECKS);
                self.has_temperature |= self.health.len() >= TEMPERATURE_CHECKS
                    && recent
                        .into_iter()
                        .all(|(_, h)| (h.temperature - STUCK_TEMPERATURE).abs() >= 0.05);
            }
            Message::Csi(csi) => {
                self.waterfall.push(&csi);
                push_capped(&mut self.energy, signal::mean(&csi.amplitudes), 60);
                self.sensor.push(&csi);
                self.csi.push_back((self.now, *csi));
            }
            Message::Advert(advert) => self.on_advert(advert),
            Message::Inspection { mac, finding } => self.on_finding(mac, finding),
        }
    }

    fn wifi_device(&mut self, mac: String, reading: Reading, is_router: bool) -> &mut WifiDevice {
        let now = self.now;
        let router_offset = self.router_offset;
        let measured = self.measured_distance(&mac);
        let device = self
            .wifi_devices
            .entry(mac.clone())
            .or_insert_with(|| WifiDevice {
                network: mac.clone(),
                mac,
                is_router: false,
                ssid: None,
                security: "?".into(),
                channel: 0,
                rssi: Rssi::default(),
                estimate: Estimate {
                    distance: 0.0,
                    nearest: 0.0,
                    farthest: 0.0,
                },
                first_seen: now,
                traffic: Traffic::default(),
            });
        device.is_router |= is_router;
        device.rssi.push(now, reading);
        device.locate(router_offset, measured);
        device
    }

    fn on_wifi_frame(&mut self, frame: WifiFrame) {
        if frame.sender == Sender::Relay && !self.wifi_devices.contains_key(&frame.mac) {
            return;
        }
        let now = self.now;
        let device = self.wifi_device(
            frame.mac.clone(),
            frame.reading,
            frame.sender == Sender::Router,
        );
        device.traffic.add(now, &frame);
        device.channel = frame.channel;
        device.network = frame.network;
        self.calibrate_router();
    }

    fn on_scanned_router(&mut self, scanned: ScannedRouter) {
        let device = self.wifi_device(scanned.bssid, scanned.rssi.into(), true);
        if !scanned.ssid.is_empty() || device.ssid.is_none() {
            device.ssid = Some(scanned.ssid);
        }
        device.security = scanned.security;
        device.channel = scanned.channel;
    }

    fn measured_distance(&self, mac: &str) -> Option<f32> {
        self.router_distance
            .filter(|_| self.measured_router.as_deref() == Some(mac))
    }

    fn calibrate_router(&mut self) {
        let (Some(meters), None, Some(ssid)) =
            (self.router_distance, self.router_offset, self.ssid())
        else {
            return;
        };
        let own = self
            .routers()
            .into_iter()
            .find(|d| d.ssid.as_deref() == Some(ssid) && d.rssi.samples >= CALIBRATION_SAMPLES);
        if let Some(router) = own {
            let expected = ROUTER_LEVEL_AT_1M - 10.0 * WIFI_PATH_LOSS * meters.log10();
            let offset = router.rssi.steady.level - expected;
            let mac = router.mac.clone();
            self.router_offset = Some(offset);
            for device in self.wifi_devices.values_mut() {
                let measured = (device.mac == mac).then_some(meters);
                device.locate(Some(offset), measured);
            }
            self.measured_router = Some(mac);
            self.notice = format!("Router distances calibrated ({offset:+.0} dB)");
        }
    }

    pub fn calibrate_selected(&mut self) {
        if self.is_replay() {
            return;
        }
        self.notice = self.calibrate().unwrap_or_else(|problem| problem);
    }

    fn calibrate(&mut self) -> Result<String, String> {
        let selected = self
            .bluetooth_view
            .selected
            .as_ref()
            .filter(|_| self.active == ActiveTable::Bluetooth);
        let device = selected
            .and_then(|mac| self.devices.get(mac))
            .ok_or("Press Tab for Bluetooth, pick a device with the arrow keys, then press c")?;
        if device.rssi.samples < BLUETOOTH_CALIBRATION_SAMPLES {
            return Err(format!(
                "{} needs a few more seconds of signal, then press c",
                device.label()
            ));
        }
        let meters = CALIBRATION_FEET * METERS_PER_FOOT;
        let level_at_1m = device.rssi.unobstructed() + 10.0 * BLUETOOTH_PATH_LOSS * meters.log10();
        let label = device.label();
        self.calibrated
            .insert(device.calibration_key().into(), level_at_1m);
        for device in self.devices.values_mut() {
            device.locate(&self.calibrated);
        }
        match write_calibration(&self.data_dir, &self.calibrated) {
            Ok(()) => Ok(format!(
                "{label} calibrated at {CALIBRATION_FEET:.0} feet and saved"
            )),
            Err(error) => Err(format!("{label} calibrated, but not saved: {error}")),
        }
    }

    fn on_advert(&mut self, advert: Advert) {
        let now = self.now;
        self.adverts.push_back(now);
        let enrolled = (advert.address_type % 2 == 1)
            .then(|| self.irks.resolve(&advert.mac))
            .flatten()
            .map(str::to_owned);
        if let Some(name) = &enrolled {
            self.unique_devices.insert(format!("irk:{name}"));
            if !self.devices.contains_key(&advert.mac) {
                if let Some(old_mac) = self.devices.iter().find_map(|(mac, device)| {
                    (device.enrolled_as.as_ref() == Some(name)).then(|| mac.clone())
                }) {
                    let mut device = self.devices.remove(&old_mac).unwrap();
                    device.mac.clone_from(&advert.mac);
                    device.address_type = advert.address_type;
                    if self.bluetooth_view.selected.as_ref() == Some(&old_mac) {
                        self.bluetooth_view.selected = Some(advert.mac.clone());
                    }
                    if let Some(inspection) = self.inspection.as_mut().filter(|inspection| {
                        inspection.table == ActiveTable::Bluetooth && inspection.mac == old_mac
                    }) {
                        inspection.mac.clone_from(&advert.mac);
                    }
                    for (table, mac) in &mut self.cycle {
                        if *table == ActiveTable::Bluetooth && *mac == old_mac {
                            mac.clone_from(&advert.mac);
                        }
                    }
                    if self.dismissed_trackers.remove(&old_mac) {
                        self.dismissed_trackers.insert(advert.mac.clone());
                    }
                    device.previous_macs.push(old_mac);
                    self.devices.insert(advert.mac.clone(), device);
                }
            }
        } else {
            self.unique_devices.insert(advert.mac.clone());
        }
        let device = self
            .devices
            .entry(advert.mac.clone())
            .or_insert_with(|| Device {
                mac: advert.mac,
                name: String::new(),
                enrolled_as: None,
                previous_macs: Vec::new(),
                vendor_id: String::new(),
                services: Vec::new(),
                category: None,
                tracker: None,
                rssi: Rssi::default(),
                estimate: Estimate {
                    distance: 0.0,
                    nearest: 0.0,
                    farthest: 0.0,
                },
                level: advert.reading.rssi as f32,
                is_calibrated: false,
                tx_power: None,
                address_type: advert.address_type,
                accepts_connections: false,
                tracker_heard: 0.0,
                alone_since: None,
                alone_heard: 0.0,
                first_seen: now,
                jump: 0.0,
            });
        let broadcast = advert.broadcast.unwrap_or_default();
        if !broadcast.name.is_empty() {
            device.name = broadcast.name;
        }
        if let Some(name) = enrolled {
            if device.name.is_empty() {
                device.name.clone_from(&name);
            }
            device.enrolled_as = Some(name);
        }
        if broadcast.tracker.is_some() {
            device.tracker = broadcast.tracker;
            device.tracker_heard = now;
        } else if now - device.tracker_heard > TRACKER_GRACE {
            device.tracker = None;
        }
        if !broadcast.vendor_id.is_empty() {
            device.vendor_id = broadcast.vendor_id;
        }
        if !broadcast.services.is_empty() {
            device.services = broadcast.services;
        }
        device.category = broadcast.category.or(device.category);
        device.rssi.push(now, advert.reading);
        device.jump = (device.rssi.level - device.level).abs();
        device.level += 0.55 * (device.rssi.level - device.level);
        device.tx_power = broadcast.tx_power.or(device.tx_power);
        device.accepts_connections |= advert.accepts_connections;
        device.locate(&self.calibrated);
        device.forget_silent_tracker(now, self.bluetooth_resumed);
        device.watch_tracker(now);
    }

    fn refresh(&mut self) {
        let now = self.now;
        if self
            .focus_asked
            .take_if(|asked| now - *asked > FOCUS_REPLY)
            .is_some()
        {
            self.wants_focus = self.bluetooth_paused;
            self.notice = "The board didn't answer. It may need: pio run -t upload".into();
        }
        for device in self.devices.values_mut() {
            device.forget_silent_tracker(now, self.bluetooth_resumed);
        }
        self.connecting
            .take_if(|(_, started)| now - *started > BLUETOOTH_PAUSE_LIMIT);
        if self.connecting.is_some() {
            self.bluetooth_resumed = now;
        }
        let resumed = self.bluetooth_resumed;
        self.devices.retain(|_, device| {
            let timeout = if device.name.is_empty() {
                DEVICE_TIMEOUT
            } else {
                NAMED_DEVICE_TIMEOUT
            };
            now - device.rssi.last_seen.max(resumed) <= timeout
        });
        self.wifi_devices
            .retain(|_, device| now - device.rssi.last_seen <= WIFI_TIMEOUT);
        self.live.retain(|(time, _)| now - time <= LIVE_HISTORY);
        self.csi.retain(|(time, _)| now - time <= CSI_HISTORY);
        while self.health.len() > 1 && now - self.health[0].0 > HEALTH_HISTORY {
            self.health.pop_front();
        }
        self.serial_bytes
            .retain(|(time, _)| now - time <= SERIAL_WINDOW);
        self.adverts.retain(|time| now - time <= LIVE_HISTORY);

        if now - self.motion_updated < 0.1 && now > 0.0 {
            return;
        }
        self.motion_updated = now;
        let is_receiving = self.csi.back().is_some_and(|(time, _)| now - time <= 1.2);
        let reading = if is_receiving {
            self.sensor.score(now, self.sensitivity)
        } else {
            None
        };
        let has_csi = reading.is_some();
        let csi = reading.unwrap_or(0);
        let traffic = signal::traffic_change(&self.same_channel(1.0), &self.same_channel(6.0));
        let bluetooth = self.bluetooth_motion();
        let blend = CSI_WEIGHT * csi as f32 + BLUETOOTH_WEIGHT * bluetooth as f32;
        let target = if !has_csi {
            traffic.max(bluetooth) as f32
        } else if csi >= SMALL_THRESHOLD || blend >= MOTION_THRESHOLD as f32 {
            blend.max(csi as f32)
        } else {
            blend.min(SMALL_THRESHOLD as f32 - 1.0)
        };
        if has_csi && !self.presence.has_csi && target < SMALL_THRESHOLD as f32 {
            self.smoothed_motion = self.smoothed_motion.min(target);
        }
        let speed = if target > self.smoothed_motion {
            0.7
        } else {
            0.3
        };
        self.smoothed_motion += speed * (target - self.smoothed_motion);
        let fused = signal::score(self.smoothed_motion);
        let is_small = has_csi && fused >= SMALL_THRESHOLD;
        if fused >= MOTION_THRESHOLD || is_small {
            self.last_motion = Some(now);
        }
        let newest = [
            self.live.back().map(|(time, _)| *time),
            self.csi.back().map(|(time, _)| *time),
            self.adverts.back().copied(),
        ];
        let has_data = newest
            .into_iter()
            .flatten()
            .any(|time| now - time <= DATA_TIMEOUT);
        let status = match self.last_motion {
            _ if !has_data => Status::Waiting,
            _ if fused >= MOTION_THRESHOLD => Status::Motion,
            _ if is_small => Status::Small,
            Some(time) if now - time <= PRESENCE_HOLD => Status::Present,
            _ => Status::Quiet,
        };
        self.presence = Presence {
            status,
            fused,
            csi,
            traffic,
            bluetooth,
            has_csi,
        };
        self.motion_history
            .push_back((now, fused, is_small || fused >= MOTION_THRESHOLD));
        self.motion_history
            .retain(|(time, ..)| now - time <= PRESENCE_HOLD);
    }

    pub fn tracker_alerts(&self) -> Vec<&Device> {
        if self.bluetooth_paused {
            return Vec::new();
        }
        self.devices()
            .into_iter()
            .filter(|device| {
                device
                    .alone_since
                    .is_some_and(|since| self.now - since >= TRACKER_STAY)
                    && self.now - device.alone_heard <= TRACKER_GRACE
                    && !self.dismissed_trackers.contains(&device.mac)
            })
            .collect()
    }

    pub fn dismiss_trackers(&mut self) {
        let macs: Vec<String> = self
            .tracker_alerts()
            .iter()
            .map(|device| device.mac.clone())
            .collect();
        if !macs.is_empty() {
            self.notice = "Tracker alert dismissed until its address changes".into();
            self.dismissed_trackers.extend(macs);
        }
    }

    pub fn board_rate(&self) -> u32 {
        let asked = self.rate_hz as u32;
        self.health
            .back()
            .map_or(asked, |(_, health)| match &health.workload {
                Some(workload) => workload.rate_hz,
                None => asked.min(OLD_FIRMWARE_RATE),
            })
    }

    pub fn serial_bytes_per_second(&self) -> f64 {
        let bytes: usize = self.serial_bytes.iter().map(|(_, bytes)| bytes).sum();
        bytes as f64 / self.now.clamp(1.0, SERIAL_WINDOW)
    }

    pub fn live_within(&self, seconds: f64) -> Vec<&Live> {
        self.live
            .iter()
            .filter(|(time, _)| self.now - time <= seconds)
            .map(|(_, live)| live)
            .collect()
    }

    fn same_channel(&self, seconds: f64) -> Vec<&Live> {
        let current = self.live.back().map(|(_, live)| live.channel);
        let changed_at = self
            .live
            .iter()
            .rev()
            .find(|(_, live)| Some(live.channel) != current)
            .map_or(f64::MIN, |(time, _)| *time);
        self.live
            .iter()
            .filter(|(time, _)| *time > changed_at && self.now - time <= seconds)
            .map(|(_, live)| live)
            .collect()
    }

    fn bluetooth_motion(&self) -> u8 {
        let nearby: Vec<&Device> = self
            .devices
            .values()
            .filter(|d| d.zone() != Zone::Far && self.now - d.rssi.last_seen <= DEVICE_TIMEOUT)
            .collect();
        let arrivals = self.arrivals() as f32;
        if nearby.is_empty() {
            return signal::score(arrivals * 10.0);
        }
        let fresh: Vec<&&Device> = nearby
            .iter()
            .filter(|d| self.now - d.rssi.last_seen <= 1.5)
            .collect();
        let jumps: Vec<f32> = fresh.iter().map(|d| d.jump).collect();
        let largest = jumps.iter().copied().fold(0.0, f32::max);
        let unsettled = fresh
            .iter()
            .filter(|d| d.jump >= 2.0 || d.rssi.recent_deviation(self.now) >= 1.8)
            .count();
        let fraction = unsettled as f32 / nearby.len() as f32;
        signal::score(
            55.0 * fraction
                + (largest * 4.0 + signal::mean(&jumps) * 3.0).min(35.0)
                + (arrivals * 5.0).min(10.0),
        )
    }

    pub fn change_sensitivity(&mut self, delta: i8) {
        self.sensitivity = self.sensitivity.saturating_add_signed(delta).clamp(1, 10);
        self.notice = format!("Motion sensitivity {} of 10", self.sensitivity);
    }

    pub fn peak_motion(&self) -> u8 {
        self.motion_history
            .iter()
            .map(|(_, score, _)| *score)
            .max()
            .unwrap_or(0)
    }

    pub fn moving_percent(&self) -> usize {
        let moving = self
            .motion_history
            .iter()
            .filter(|(_, _, is_moving)| *is_moving)
            .count();
        100 * moving / self.motion_history.len().max(1)
    }

    pub fn arrivals(&self) -> usize {
        if self.now - self.focus_ended <= FOCUS_RECOVERY {
            return 0;
        }
        self.devices
            .values()
            .filter(|d| self.now - d.first_seen <= 10.0)
            .count()
    }

    pub fn devices(&self) -> Vec<&Device> {
        let mut devices: Vec<&Device> = self.devices.values().collect();
        devices.sort_by(|a, b| {
            a.estimate
                .distance
                .total_cmp(&b.estimate.distance)
                .then_with(|| a.mac.cmp(&b.mac))
        });
        devices
    }

    pub fn wifi_devices(&self) -> Vec<&WifiDevice> {
        let mut devices: Vec<&WifiDevice> = self.wifi_devices.values().collect();
        devices.sort_by(|a, b| {
            a.estimate
                .distance
                .total_cmp(&b.estimate.distance)
                .then_with(|| a.mac.cmp(&b.mac))
        });
        devices
    }

    pub fn routers(&self) -> Vec<&WifiDevice> {
        self.wifi_devices()
            .into_iter()
            .filter(|d| d.is_router)
            .collect()
    }

    pub fn wifi_label(&self, device: &WifiDevice) -> String {
        let tail = &device.mac[8..];
        let maker = || match vendors::hardware(&device.mac) {
            Some(vendor) => format!("{vendor} {tail}"),
            None if vendors::is_private(&device.mac) => format!("Private {tail}"),
            None => device.mac.clone(),
        };
        match device.ssid.as_deref() {
            Some(ssid) if !ssid.is_empty() => ssid.into(),
            Some(_) if device.is_router => format!("(hidden) {}", maker()),
            None if device.is_router => format!("(name unknown) {}", maker()),
            _ => match self
                .wifi_devices
                .get(&device.network)
                .and_then(|r| r.ssid.as_deref())
            {
                Some(ssid) if !ssid.is_empty() => format!("{} on {ssid}", maker()),
                _ => maker(),
            },
        }
    }

    fn by_distance(&self) -> Vec<(ActiveTable, String)> {
        let wifi = self
            .wifi_devices
            .values()
            .map(|d| (d.estimate.distance, ActiveTable::Wifi, &d.mac));
        let bluetooth = self
            .devices
            .values()
            .map(|d| (d.estimate.distance, ActiveTable::Bluetooth, &d.mac));
        let mut all: Vec<_> = wifi.chain(bluetooth).collect();
        all.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.2.cmp(b.2)));
        all.into_iter()
            .map(|(_, table, mac)| (table, mac.clone()))
            .collect()
    }

    pub fn cycle_distance(&mut self, delta: isize) {
        if self.now - self.cycled_at > CYCLE_PAUSE {
            self.cycle.clear();
        }
        self.cycled_at = self.now;
        let nearest = self.by_distance();
        let mut all = std::mem::take(&mut self.cycle);
        all.retain(|device| nearest.contains(device));
        let current = (self.active, self.active_view().selected.clone());
        if !all
            .iter()
            .any(|(table, mac)| (*table, Some(mac)) == (current.0, current.1.as_ref()))
        {
            all = nearest;
        } else {
            for device in nearest {
                if !all.contains(&device) {
                    all.push(device);
                }
            }
        }
        if all.is_empty() {
            return;
        }
        let position = all
            .iter()
            .position(|(table, mac)| (*table, Some(mac)) == (current.0, current.1.as_ref()));
        let next = match position {
            Some(index) => (index as isize + delta).rem_euclid(all.len() as isize) as usize,
            None if delta < 0 => all.len() - 1,
            None => 0,
        };
        let (table, mac) = all[next].clone();
        self.active = table;
        let is_listed = match table {
            ActiveTable::Wifi => self.arranged_wifi().iter().any(|d| d.mac == mac),
            ActiveTable::Bluetooth => self.arranged_bluetooth().iter().any(|d| d.mac == mac),
        };
        let view = self.active_view();
        if !is_listed {
            view.filter = None;
        }
        view.selected = Some(mac);
        self.cycle = all;
    }

    pub fn arranged_wifi(&self) -> Vec<&WifiDevice> {
        self.wifi_view.arrange(self.wifi_devices(), |device| Entry {
            name: self.wifi_label(device),
            kind: device.kind().into(),
            distance: device.estimate.distance,
            seen: self.now - device.rssi.last_seen,
        })
    }

    pub fn arranged_bluetooth(&self) -> Vec<&Device> {
        self.bluetooth_view.arrange(self.devices(), |device| Entry {
            name: device.sort_name(),
            kind: device.kind().into(),
            distance: device.estimate.distance,
            seen: self.now - device.rssi.last_seen,
        })
    }

    pub fn active_view(&mut self) -> &mut View {
        match self.active {
            ActiveTable::Wifi => &mut self.wifi_view,
            ActiveTable::Bluetooth => &mut self.bluetooth_view,
        }
    }

    pub fn switch_table(&mut self) {
        self.active = match self.active {
            ActiveTable::Wifi => ActiveTable::Bluetooth,
            ActiveTable::Bluetooth => ActiveTable::Wifi,
        };
    }

    pub fn next_filter(&mut self) {
        let kinds = match self.active {
            ActiveTable::Wifi => self
                .wifi_devices
                .values()
                .map(|d| d.kind().to_string())
                .collect(),
            ActiveTable::Bluetooth => self
                .devices
                .values()
                .map(|d| d.kind().to_string())
                .collect(),
        };
        self.active_view().next_filter(kinds);
    }

    pub fn select(&mut self, delta: isize) {
        let ids: Vec<String> = match self.active {
            ActiveTable::Wifi => self.arranged_wifi().iter().map(|d| d.mac.clone()).collect(),
            ActiveTable::Bluetooth => self
                .arranged_bluetooth()
                .iter()
                .map(|d| d.mac.clone())
                .collect(),
        };
        self.active_view().select(delta, &ids);
    }

    pub fn inspect(&mut self) {
        if self.active_view().selected.is_none() {
            self.select(0);
        }
        let Some(mac) = self.active_view().selected.clone() else {
            return;
        };
        let mut inspection = Inspection {
            mac: mac.clone(),
            target_mac: mac.clone(),
            table: self.active,
            status: String::new(),
            is_running: false,
            joinable: None,
            address: None,
            ports: Vec::new(),
            services: Vec::new(),
            values: Vec::new(),
            details: Vec::new(),
            scroll: Cell::new(0),
        };
        let command = match self.active {
            _ if self.replay.is_some() => {
                Err("This is a recording, so there is no board to ask".to_string())
            }
            ActiveTable::Bluetooth => match self.devices.get(&mac) {
                _ if self.bluetooth_paused => {
                    Err("Bluetooth is paused. Press b on the main screen to resume it".to_string())
                }
                Some(device) if !device.accepts_connections => Err(
                    "It is only broadcasting right now, so it cannot be connected to".to_string(),
                ),
                Some(device) => Ok(format!("INSPECT BLE {mac} {}", device.address_type)),
                None => Err("This device is no longer in range".to_string()),
            },
            ActiveTable::Wifi => self.wifi_command(&mac, &mut inspection),
        };
        match command {
            Ok(command) => {
                inspection.is_running = true;
                inspection.status = match self.active {
                    ActiveTable::Bluetooth => "Connecting".into(),
                    ActiveTable::Wifi => "Looking for its address and services, up to 40s".into(),
                };
                if self.active == ActiveTable::Bluetooth && self.connecting.is_none() {
                    self.connecting = Some((mac, self.now));
                }
                self.send(command);
            }
            Err(reason) => inspection.status = reason,
        }
        self.inspection = Some(inspection);
    }

    fn wifi_command(&self, mac: &str, inspection: &mut Inspection) -> Result<String, String> {
        let device = self
            .wifi_devices
            .get(mac)
            .ok_or("This device is no longer in range")?;
        let network = if device.is_router {
            Some(device)
        } else {
            self.wifi_devices.get(&device.network)
        };
        let Some(ssid) = network.and_then(|router| router.ssid.as_deref()) else {
            return Err("Its network name is not known yet. Press Esc, then s to scan".into());
        };
        if ssid.is_empty() {
            inspection.joinable = Some(String::new());
            return Err(
                "It is on a hidden network. Press j and type the network name to see more".into(),
            );
        }
        if self.link == "connected" && self.ssid() == Some(ssid) {
            return Ok(format!("INSPECT WIFI {mac} {}", device.kind()));
        }
        inspection.joinable = Some(ssid.into());
        Err(format!(
            "The ESP32 must be on {ssid} to see services. Press j to join it"
        ))
    }

    pub fn start_join(&mut self) {
        match self
            .inspection
            .as_ref()
            .and_then(|inspection| inspection.joinable.as_deref())
        {
            Some("") => self.network_name = Some(String::new()),
            Some(_) => self.password = Some(String::new()),
            None => {}
        }
    }

    pub fn finish_network_name(&mut self) {
        let Some(name) = self.network_name.take().filter(|name| !name.is_empty()) else {
            return;
        };
        let Some(inspection) = &mut self.inspection else {
            return;
        };
        let network = self
            .wifi_devices
            .get(&inspection.mac)
            .map(|device| device.network.clone());
        if let Some(router) = network.and_then(|mac| self.wifi_devices.get_mut(&mac)) {
            router.ssid = Some(name.clone());
        }
        inspection.joinable = Some(name);
        self.password = Some(String::new());
    }

    pub fn finish_join(&mut self) {
        let ssid = self
            .inspection
            .as_mut()
            .and_then(|inspection| inspection.joinable.take());
        if let (Some(ssid), Some(password)) = (ssid, self.password.take()) {
            self.send(format!("WIFI\t{ssid}\t{password}"));
            if let Some(inspection) = &mut self.inspection {
                inspection.status = format!("Joining {ssid}. Press Enter once it is connected");
            }
            self.link = "connecting".into();
            self.wifi = Some((ssid, password));
        }
    }

    fn on_finding(&mut self, mac: String, finding: Finding) {
        if self.replay.is_some() && matches!(finding, Finding::Trying(_)) {
            self.connecting.get_or_insert((mac.clone(), self.now));
        }
        if matches!(finding, Finding::Done(_)) {
            self.connecting.take_if(|(target, _)| *target == mac);
        }
        let bluetooth_mac = self
            .inspection
            .as_ref()
            .filter(|i| i.table == ActiveTable::Bluetooth && i.target_mac == mac && i.is_running)
            .map_or(mac.as_str(), |i| i.mac.as_str());
        if let (Finding::Value { uuid, bytes }, Some(device)) =
            (&finding, self.devices.get_mut(bluetooth_mac))
        {
            if (device.name.is_empty() || device.enrolled_as.as_ref() == Some(&device.name))
                && matches!(uuid.as_str(), "2a00" | "2a24")
            {
                device.name = services::decode(uuid, bytes);
            }
        }
        let Some(inspection) = self
            .inspection
            .as_mut()
            .filter(|i| i.target_mac == mac && i.is_running)
        else {
            return;
        };
        match finding {
            Finding::Trying(attempt) => {
                inspection.status = format!("Connecting, try {attempt} of 3, up to 30s each");
                inspection.services.clear();
                inspection.values.clear();
            }
            Finding::Linked => inspection.status = "Connected, reading services".into(),
            Finding::Service(uuid) => {
                inspection.services.push(Service {
                    uuid,
                    characteristics: Vec::new(),
                });
            }
            Finding::Characteristic { uuid, permissions } => {
                if let Some(service) = inspection.services.last_mut() {
                    service.characteristics.push((uuid, permissions));
                }
            }
            Finding::Value { uuid, bytes } => inspection.values.push((uuid, bytes)),
            Finding::Address(address) => {
                inspection.status = "Found it, checking services".into();
                inspection.address = Some(address);
            }
            Finding::Port(port) => inspection.ports.push(port),
            Finding::Detail { name, value } => {
                let detail = (name, value);
                if !inspection.details.contains(&detail) {
                    inspection.details.push(detail);
                }
            }
            Finding::Done(result) => {
                inspection.is_running = false;
                inspection.status = match result.as_str() {
                    "ok" => "Finished".into(),
                    reason => format!("Stopped: {reason}"),
                };
            }
        }
    }

    pub fn unique_devices(&self) -> usize {
        self.unique_devices.len()
    }

    pub fn adverts_per_second(&self, seconds: f64) -> f64 {
        self.adverts
            .iter()
            .filter(|time| self.now - *time <= seconds)
            .count() as f64
            / seconds
    }

    pub fn csi_per_second(&self) -> f64 {
        self.csi
            .iter()
            .filter(|(time, _)| self.now - time <= 2.0)
            .count() as f64
            / 2.0
    }
}

fn push_capped(queue: &mut VecDeque<f32>, value: f32, capacity: usize) {
    if queue.len() == capacity {
        queue.pop_front();
    }
    queue.push_back(value);
}

fn read_calibration(data_dir: &Path) -> HashMap<String, f32> {
    csv::Reader::from_path(data_dir.join(CALIBRATION_FILE))
        .map(|mut reader| reader.deserialize().filter_map(Result::ok).collect())
        .unwrap_or_default()
}

fn write_calibration(data_dir: &Path, calibrated: &HashMap<String, f32>) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let mut writer = csv::Writer::from_path(data_dir.join(CALIBRATION_FILE))?;
    writer.write_record(["device", "level_at_1m"])?;
    for entry in calibrated {
        writer.serialize(entry)?;
    }
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse;
    use std::sync::mpsc::{channel, Receiver};

    fn app(wifi: Option<(String, String)>) -> (App, Receiver<String>) {
        let (_, lines) = channel();
        let (commands, sent) = channel();
        let source = Source {
            name: "test".into(),
            lines,
            commands,
        };
        (App::new(source, wifi, "unused".into(), None), sent)
    }

    fn assert_near(estimate: &Estimate, meters: f32, tolerance: f32) {
        assert!((estimate.distance / meters - 1.0).abs() < tolerance);
        assert!((estimate.nearest..estimate.farthest).contains(&meters));
    }

    fn feed(app: &mut App, now: f64, line: &str) {
        app.now = now;
        app.handle(parse(line).unwrap());
    }

    #[test]
    fn board_is_configured_at_start_and_after_reboot() {
        let (mut app, sent) = app(Some(("Home".into(), "secret".into())));
        let expected = ["RATE 200", "BLE ON", "SCAN", "WIFI\tHome\tsecret"];
        assert_eq!(sent.try_iter().collect::<Vec<_>>(), expected);
        feed(&mut app, 1.0, "BOOT");
        assert_eq!(sent.try_iter().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn wifi_focus_follows_the_board_and_survives_a_restart() {
        let (mut app, sent) = app(None);
        app.toggle_focus();
        assert_eq!(sent.try_iter().last().unwrap(), "BLE OFF");
        assert!(!app.bluetooth_paused);
        feed(&mut app, 1.0, "BLE,1,aabbcc112233,-60,127,1,1,004c,");
        feed(&mut app, 1.0, "EVENT,BLUETOOTH,OFF");
        assert!(app.bluetooth_paused);
        app.switch_table();
        app.inspect();
        assert!(!app.inspection.as_ref().unwrap().is_running);
        feed(&mut app, 2.0, "BOOT");
        assert!(!app.bluetooth_paused);
        assert!(sent.try_iter().any(|command| command == "BLE OFF"));
        feed(&mut app, 3.0, "EVENT,BLUETOOTH,OFF");
        app.toggle_focus();
        assert_eq!(sent.try_iter().last().unwrap(), "BLE ON");
        feed(&mut app, 100.0, "EVENT,BLUETOOTH,ON");
        feed(&mut app, 101.0, "BLE,1,aabbcc112244,-90,127,1,1,004c,");
        assert_eq!(app.arrivals(), 0);
        feed(&mut app, 125.0, "BLE,1,aabbcc112255,-90,127,1,1,004c,");
        assert_eq!(app.arrivals(), 1);
        feed(&mut app, 126.0, "EVENT,BLUETOOTH,OFF");
        feed(&mut app, 127.0, "BOOT");
        assert_eq!(app.arrivals(), 0);
    }

    #[test]
    fn wifi_focus_can_be_cancelled_and_gives_up_on_old_firmware() {
        let (mut app, sent) = app(None);
        app.toggle_focus();
        app.toggle_focus();
        assert_eq!(sent.try_iter().last().unwrap(), "BLE ON");
        app.toggle_focus();
        app.now = 4.0;
        app.refresh();
        assert!(app.wants_focus);
        app.now = 6.0;
        app.refresh();
        assert!(!app.wants_focus && app.notice.contains("pio run"));
        app.toggle_focus();
        feed(&mut app, 7.0, "EVENT,BLUETOOTH,OFF");
        app.now = 20.0;
        app.refresh();
        assert!(app.wants_focus && app.bluetooth_paused);
        app.toggle_focus();
        app.now = 24.0;
        app.handle(Message::Boot);
        app.now = 27.0;
        app.refresh();
        assert!(app.focus_asked.is_some());
        app.now = 40.0;
        app.refresh();
        feed(&mut app, 41.0, "EVENT,BLUETOOTH,OFF");
        assert!(app.wants_focus);
    }

    #[test]
    fn passive_mode_is_requested_without_a_network() {
        let (_app, sent) = app(None);
        assert_eq!(sent.try_iter().last().unwrap(), "PASSIVE");
    }

    #[test]
    fn device_tracking_matches_python_dashboard() {
        let (mut app, _sent) = app(None);
        for i in 0..10 {
            let now = 200.0 + i as f64 * 0.25;
            feed(
                &mut app,
                now,
                &format!("BLE,{i},aabbcc112233,{},127,0,1,004c,A", -60 - (i % 3) * 4),
            );
            feed(&mut app, now, &format!("BLE,{i},aabbcc112244,-65,4,0,1,,B"));
        }
        let devices = app.devices();
        assert_eq!(devices[0].mac_address(), "AA:BB:CC:11:22:44");
        assert_eq!(
            devices.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["B", "A"]
        );
        assert_near(&devices[0].estimate, 1.0, 0.25);
        assert!((devices[1].level + 63.913).abs() < 0.001);
        assert!(devices[1].rssi.is_moving() && !devices[0].rssi.is_moving());
        assert_eq!(app.bluetooth_motion(), 38);
    }

    #[test]
    fn enrolled_ble_device_survives_address_rotation() {
        let (mut app, sent) = app(None);
        let irk = [0x12; 16];
        app.enroll(EnrolledDevice {
            name: "My phone".into(),
            irk,
        });
        let first = crate::irk::generate_rpa(&irk, [0, 1, 2]);
        let second = crate::irk::generate_rpa(&irk, [0, 3, 4]);
        feed(&mut app, 1.0, &format!("BLE,1,{first},-60,127,1,1,,"));
        app.switch_table();
        app.bluetooth_view.selected = Some(first.clone());
        app.inspect();
        assert_eq!(
            sent.try_iter().last(),
            Some(format!("INSPECT BLE {first} 1"))
        );
        for now in [2.0, 3.0] {
            feed(&mut app, now, &format!("BLE,2,{second},-64,127,1,1,,"));
        }

        let device = &app.devices[&second];
        assert_eq!(app.devices.len(), 1);
        assert_eq!(device.mac, second);
        assert_eq!(device.previous_macs, std::slice::from_ref(&first));
        assert_eq!(device.enrolled_as.as_deref(), Some("My phone"));
        assert_eq!(device.name, "My phone");
        assert_eq!(device.first_seen, 1.0);
        assert_eq!(device.rssi.samples, 3);
        assert_eq!(app.unique_devices(), 1);
        assert_eq!(app.bluetooth_view.selected.as_ref(), Some(&second));
        assert_eq!(app.inspection.as_ref().unwrap().mac, second);

        feed(&mut app, 4.0, &format!("DONE,{first},ok"));
        assert_eq!(app.inspection.as_ref().unwrap().status, "Finished");
        assert!(app.connecting.is_none());

        app.now = 400.0;
        app.refresh();
        assert!(app.devices.is_empty());
        feed(&mut app, 401.0, &format!("BLE,3,{first},-60,127,1,1,,"));
        assert_eq!(app.unique_devices(), 1);
    }

    #[test]
    fn unenrolled_and_public_addresses_are_not_linked() {
        let (mut app, _sent) = app(None);
        let irk = [0x12; 16];
        app.enroll(EnrolledDevice {
            name: "Enrolled".into(),
            irk,
        });
        for (key, address_type) in [(&irk, 0), (&[0x34; 16], 1)] {
            for nonce in [1, 2] {
                let mac = crate::irk::generate_rpa(key, [0, 0, nonce]);
                feed(
                    &mut app,
                    f64::from(nonce),
                    &format!("BLE,1,{mac},-60,127,{address_type},1,,Unlinked"),
                );
            }
        }
        assert_eq!(app.devices.len(), 4);
        assert_eq!(app.unique_devices(), 4);
        assert!(app
            .devices
            .values()
            .all(|device| device.enrolled_as.is_none() && device.previous_macs.is_empty()));
    }

    #[test]
    fn presence_outlasts_motion_then_clears() {
        let (mut app, _sent) = app(None);
        let mut run = |from: u32, to: u32, swing: f32| {
            for i in from * 25..to * 25 {
                let seconds = i as f64 / 25.0;
                let tilted = 32 + (swing * (seconds * 4.0).sin() as f32) as i32;
                let iq = format!("01{tilted:02x}").repeat(32) + &"0120".repeat(32);
                feed(
                    &mut app,
                    seconds,
                    &format!("CSI,{},11,-60,-95,0,{iq}", i * 40),
                );
                app.refresh();
            }
            app.presence.status
        };
        assert_eq!(run(1, 20, 0.0), Status::Quiet);
        assert_eq!(run(20, 25, 20.0), Status::Motion);
        assert_eq!(run(25, 60, 0.0), Status::Present);
        assert_eq!(run(60, 120, 0.0), Status::Quiet);
        assert_eq!(
            (app.peak_motion() < MOTION_THRESHOLD, app.moving_percent()),
            (true, 0)
        );
        app.now += 10.0;
        app.refresh();
        assert_eq!(app.presence.status, Status::Waiting);
    }

    #[test]
    fn sparse_csi_falls_back_to_other_signals() {
        let (mut app, _sent) = app(None);
        let iq = "0120".repeat(64);
        for i in 0..20 {
            feed(
                &mut app,
                i as f64,
                &format!("CSI,{},11,-60,-95,0,{iq}", i * 1000),
            );
            app.refresh();
            assert!(!app.presence.has_csi);
        }
    }

    #[test]
    fn csi_gaps_do_not_change_the_usual_level_or_leave_movement_behind() {
        let (mut app, _sent) = app(None);
        let feed_csi = |app: &mut App, from: u32, to: u32, swing: f32| {
            for i in from * 25..to * 25 {
                let seconds = i as f64 / 25.0;
                let tilted = 32 + (swing * (seconds * 4.0).sin() as f32) as i32;
                let iq = format!("01{tilted:02x}").repeat(32) + &"0120".repeat(32);
                feed(app, seconds, &format!("CSI,{},11,-60,-95,0,{iq}", i * 40));
                if !app.presence.has_csi && from == 200 {
                    app.smoothed_motion = 24.0;
                }
                app.refresh();
            }
        };
        feed_csi(&mut app, 1, 21, 0.0);
        feed_csi(&mut app, 21, 24, 20.0);
        let before = app.presence.csi;
        for second in 26..200 {
            app.now = second as f64;
            app.refresh();
            assert!(!app.presence.has_csi);
        }
        app.last_motion = None;
        feed_csi(&mut app, 200, 205, 0.0);
        assert!(app.presence.has_csi);
        assert_eq!(app.last_motion, None);
        feed_csi(&mut app, 205, 208, 20.0);
        assert!(
            app.presence.csi + 5 >= before,
            "{} vs {before}",
            app.presence.csi
        );
    }

    #[test]
    fn channel_hops_do_not_count_as_motion() {
        let (mut app, _sent) = app(None);
        for i in 1..200 {
            let (channel, rssi, packets) = if i / 40 % 2 == 0 {
                (1, -90, 2)
            } else {
                (11, -60, 30)
            };
            feed(
                &mut app,
                i as f64 * 0.1,
                &format!("LIVE,{i},{channel},{packets},{rssi},-50,-127,1,1,0"),
            );
            app.refresh();
            assert_eq!(app.presence.traffic, 0, "sample {i}");
        }
    }

    #[test]
    fn routers_and_their_clients_are_told_apart() {
        let (mut app, _sent) = app(None);
        feed(
            &mut app,
            1.0,
            "WDEV,1,20c047aabbcc,-70,11,D,20c047aabbcc,1,100,50,1,1",
        );
        assert!(app.wifi_devices().is_empty());
        feed(&mut app, 1.0, "AP,20c047aabbcc,11,-70,WPA2,Home");
        feed(
            &mut app,
            1.0,
            "WDEV,1,da5056000004,-55,11,C,20c047aabbcc,1,100,50,1,1",
        );
        let labels: Vec<String> = app
            .wifi_devices()
            .iter()
            .map(|d| app.wifi_label(d))
            .collect();
        assert_eq!(labels, ["Private 0004 on Home", "Home"]);
        assert_near(&app.routers()[0].estimate, 11.659, 0.25);
        assert_eq!(app.routers().len(), 1);
    }

    #[test]
    fn cycling_visits_every_device_by_distance_and_wraps() {
        let (mut app, _sent) = app(None);
        app.cycle_distance(1);
        assert_eq!(app.active_view().selected, None);
        feed(&mut app, 1.0, "BLE,1,aabbcc112233,-50,127,0,1,,Near");
        feed(&mut app, 1.0, "AP,20c047aabbcc,11,-65,WPA2,Home");
        feed(&mut app, 1.0, "BLE,1,aabbcc112244,-95,127,0,1,,Far");
        app.bluetooth_view.filter = Some("nothing".into());
        let mut step = |delta| {
            app.cycle_distance(delta);
            app.active_view().selected.clone().unwrap()
        };
        assert_eq!(step(1), "aabbcc112233");
        assert_eq!(step(1), "20c047aabbcc");
        assert_eq!(step(1), "aabbcc112244");
        assert_eq!(step(1), "aabbcc112233");
        assert_eq!(step(-1), "aabbcc112244");
        assert_eq!(app.bluetooth_view.filter, None);
    }

    #[test]
    fn unnamed_devices_sort_after_named_ones() {
        let (mut app, _sent) = app(None);
        feed(&mut app, 1.0, "BLE,1,001122334455,-50,127,0,1,,");
        feed(&mut app, 1.0, "BLE,1,aabbcc112233,-60,127,0,1,,Watch");
        app.bluetooth_view.sort_by(crate::view::SortKey::Name);
        let names: Vec<&str> = app
            .arranged_bluetooth()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(names, ["Watch", ""]);
    }

    #[test]
    fn calibration_corrects_distances() {
        let (mut app, _sent) = app(Some(("Home".into(), String::new())));
        app.router_distance = Some(5.0);
        for i in 0..30 {
            let now = i as f64 * 0.5;
            feed(&mut app, now, "AP,20c047aabbcc,11,-70,WPA2,Home");
            feed(
                &mut app,
                now,
                "WDEV,1,20c047aabbcc,-70,11,B,20c047aabbcc,1,100,50,1,1",
            );
        }
        assert_near(&app.routers()[0].estimate, 5.0, 0.02);
    }

    #[test]
    fn a_measured_router_shows_the_distance_that_was_entered() {
        for meters in [2.0, 6.0, 18.0, 40.0] {
            let (mut app, _sent) = app(Some(("Home".into(), String::new())));
            app.router_distance = Some(meters);
            for i in 0..40 {
                let now = i as f64 * 0.5;
                feed(&mut app, now, "AP,20c047aabbcc,11,-70,WPA2,Home");
                feed(
                    &mut app,
                    now,
                    "WDEV,1,20c047aabbcc,-70,11,B,20c047aabbcc,1,100,50,1,1",
                );
            }
            assert_near(&app.routers()[0].estimate, meters, 0.03);
        }
    }

    #[test]
    fn the_last_health_report_is_kept_when_the_board_goes_silent() {
        let (mut app, _sent) = app(None);
        for second in 1..100 {
            feed(&mut app, second as f64, "HEALTH,5000,53.3,power on,240,90000,80000,60000,300000,12,5000,10010,850,3,32,1,2,64,0,4,64,7");
            app.refresh();
        }
        assert!(app.health.len() <= 61 && !app.has_temperature);
        app.now = 500.0;
        app.refresh();
        assert_eq!(app.health.len(), 1);
    }

    #[test]
    fn one_damaged_temperature_does_not_count_as_a_working_sensor() {
        let (mut app, _sent) = app(None);
        let mut report = |temperature: &str| {
            let line = format!("HEALTH,5000,{temperature},power on,240,90000,80000,60000,300000,12,5000,10010,850,3,32,1,2,64,0,4,64,7");
            feed(&mut app, 1.0, &line);
            app.has_temperature
        };
        assert!(!["53.3", "53.3", "5.3", "53.3"]
            .map(&mut report)
            .contains(&true));
        assert_eq!(
            ["48.0", "48.5", "49.0", "53.3"].map(&mut report),
            [false, false, true, true]
        );
        feed(&mut app, 2.0, "BOOT");
        assert!(!app.has_temperature);
    }

    #[test]
    fn cycling_keeps_its_place_when_an_address_rotates() {
        let (mut app, _sent) = app(None);
        let irk = [0x12; 16];
        app.enroll(EnrolledDevice {
            name: "Phone".into(),
            irk,
        });
        let first = crate::irk::generate_rpa(&irk, [0, 1, 2]);
        let second = crate::irk::generate_rpa(&irk, [0, 3, 4]);
        feed(&mut app, 1.0, "BLE,1,aabbcc000001,-50,127,0,1,,A");
        feed(&mut app, 1.0, &format!("BLE,1,{first},-60,127,1,1,,"));
        feed(&mut app, 1.0, "BLE,1,aabbcc000003,-90,127,0,1,,C");
        app.cycle_distance(1);
        app.cycle_distance(1);
        assert_eq!(app.bluetooth_view.selected.as_ref(), Some(&first));
        for _ in 0..12 {
            feed(&mut app, 2.0, &format!("BLE,1,{second},-30,127,1,1,,"));
        }
        assert_eq!(app.devices()[0].mac, second);
        app.cycle_distance(1);
        assert_eq!(app.bluetooth_view.selected.as_deref(), Some("aabbcc000003"));
    }

    #[test]
    fn only_lingering_trackers_without_their_owner_raise_an_alert() {
        let (mut app, _sent) = app(None);
        let hear = |app: &mut App, now: f64, id: u8, rssi: i8, payload: &[u8]| {
            app.now = now;
            let head = [2, 0xd2, 0, 0, 0, 0, id, rssi as u8, 1, 0, 0, 1, 2];
            let packet = Packet::Frame([&head[..], payload].concat());
            app.handle(read(&packet).unwrap());
        };
        let away = [&[0x1e, 0xff, 0x4c, 0, 0x12, 0x19, 0x10][..], &[7; 24]].concat();
        let near = [7, 0xff, 0x4c, 0, 0x12, 2, 0x10, 1];
        for second in (0..=600).step_by(20) {
            let now = second as f64;
            assert!(app.tracker_alerts().is_empty());
            hear(&mut app, now, 1, -60, &away);
            hear(&mut app, now, 2, -60, &near);
            hear(&mut app, now, 3, -97, &away);
            if second > 300 {
                hear(&mut app, now, 4, -60, &away);
            }
            app.refresh();
        }
        let macs = |app: &App| -> Vec<String> {
            app.tracker_alerts().iter().map(|d| d.mac.clone()).collect()
        };
        assert_eq!(macs(&app), ["d20000000001"]);
        assert_eq!(app.tracker_alerts()[0].kind(), "AirTag");
        app.bluetooth_paused = true;
        assert!(app.tracker_alerts().is_empty());
        app.bluetooth_paused = false;
        assert_eq!(app.tracker_alerts().len(), 1);
        app.dismiss_trackers();
        assert!(app.tracker_alerts().is_empty());
        hear(&mut app, 610.0, 2, -60, &away);
        assert!(app.tracker_alerts().is_empty());
        for second in (620..=1200).step_by(10) {
            assert!(!macs(&app).contains(&"d20000000002".into()));
            hear(&mut app, second as f64, 2, -60, &away);
        }
        hear(&mut app, 1210.0, 2, -60, &away);
        assert_eq!(macs(&app), ["d20000000002"]);
        hear(&mut app, 1220.0, 2, -60, &[4, 0x16, 0x2c, 0xfe, 1]);
        assert_eq!(macs(&app), ["d20000000002"]);
        hear(&mut app, 1230.0, 2, -60, &near);
        assert!(app.tracker_alerts().is_empty());
        assert_eq!(app.devices["d20000000002"].alone_since, None);
    }

    #[test]
    fn a_long_silence_restarts_the_tracker_timer() {
        let (mut app, _sent) = app(None);
        let payload = [5, 0x09, b'T', b'i', b'l', b'e', 4, 0x16, 0xed, 0xfe, 2];
        let head = [2, 0xd2, 0, 0, 0, 0, 1, -60i8 as u8, 1, 0, 0, 1, 2];
        let packet = Packet::Frame([&head[..], &payload].concat());
        let hear = |app: &mut App, now: f64| {
            app.now = now;
            app.refresh();
            app.handle(read(&packet).unwrap());
        };
        for now in [10.0, 40.0, 290.0, 540.0, 790.0] {
            hear(&mut app, now);
            assert!(app.tracker_alerts().is_empty());
        }
        assert_eq!(app.devices["d20000000001"].alone_since, Some(790.0));
        let inspect = |app: &mut App, from: u32, to: u32| {
            app.connecting = Some(("aabbcc112233".into(), from as f64));
            for second in from..to {
                app.now = second as f64;
                app.refresh();
            }
            app.connecting = None;
        };
        inspect(&mut app, 800, 880);
        hear(&mut app, 890.0);
        assert_eq!(app.devices["d20000000001"].alone_since, Some(790.0));
        inspect(&mut app, 1100, 1105);
        hear(&mut app, 1110.0);
        assert_eq!(app.devices["d20000000001"].alone_since, Some(1110.0));
    }

    #[test]
    fn dismissed_trackers_stay_dismissed_when_an_enrolled_address_rotates() {
        let (mut app, _sent) = app(None);
        let irk = [0x12; 16];
        app.enroll(EnrolledDevice {
            name: "Keys".into(),
            irk,
        });
        let first = crate::irk::generate_rpa(&irk, [0, 1, 2]);
        let second = crate::irk::generate_rpa(&irk, [0, 3, 4]);
        app.dismissed_trackers.insert(first.clone());
        feed(&mut app, 1.0, &format!("BLE,1,{first},-60,127,1,1,,"));
        feed(&mut app, 2.0, &format!("BLE,1,{second},-60,127,1,1,,"));
        assert!(app.dismissed_trackers.contains(&second));
    }

    #[test]
    fn old_firmware_shows_the_rate_it_can_reach() {
        let (mut app, _sent) = app(None);
        assert_eq!(app.board_rate(), 200);
        let line = "HEALTH,5000,48.0,power on,240,90000,80000,60000,300000,12,5000,10010,850,3,32,1,2,64,0,4,64,7";
        feed(&mut app, 1.0, line);
        assert_eq!(app.board_rate(), 100);
        feed(&mut app, 2.0, &format!("{line},70,5,180,2"));
        assert_eq!(app.board_rate(), 180);
    }

    #[test]
    fn fast_replays_reach_the_same_result_as_slow_ones() {
        let packets: crate::recording::Packets = (0..500)
            .map(|i| {
                let iq = "0120".repeat(64);
                let line = format!("CSI,{},11,-60,-95,0,{iq}", i * 20);
                (i as f64 * 0.02, line.into())
            })
            .collect();
        let play = |speed: f64| {
            let (mut app, _sent) = app(None);
            app.replay = Some(Replay::new(packets.clone(), speed));
            app.started = Instant::now() - std::time::Duration::from_secs_f64(9.0 / speed);
            app.update();
            let blank = app
                .waterfall
                .changes(30)
                .iter()
                .filter(|r| r.is_none())
                .count();
            (app.presence.csi, blank, (app.now - 9.0).abs() < 1.0)
        };
        assert_eq!(play(1.0), play(20.0));
        assert_eq!(play(20.0).1, 0);
    }

    #[test]
    fn replays_keep_devices_through_a_recorded_inspection() {
        let (mut app, _sent) = app(None);
        app.replay = Some(Replay::new([(0.0, "BOOT".into())].into(), 1.0));
        feed(&mut app, 1.0, "BLE,1,aabbcc112233,-60,127,1,1,004c,");
        feed(&mut app, 2.0, "TRYING,ddeeff112233,1");
        for second in 3..92 {
            app.step(second as f64, Vec::new());
        }
        feed(&mut app, 92.0, "DONE,ddeeff112233,no answer");
        app.step(93.0, Vec::new());
        assert_eq!(app.devices().len(), 1);
        app.step(160.0, Vec::new());
        assert!(app.devices().is_empty());
    }

    #[test]
    fn passive_recordings_start_passive() {
        let (mut app, _sent) = app(None);
        feed(&mut app, 1.0, "EVENT,PASSIVE");
        assert_eq!(app.known_state(), ["EVENT,PASSIVE"]);
    }

    #[test]
    fn a_replayed_recording_shows_the_same_state() {
        let folder = std::env::temp_dir().join(format!("espresense-replay-{}", std::process::id()));
        let (mut live, _sent) = app(Some(("Home".into(), "secret".into())));
        live.data_dir = folder.clone();
        live.step(1.0, vec!["EVENT,CONNECTED,192.168.1.9,Home".into()]);
        live.step(1.1, vec!["AP,20c047aabbcc,11,-60,WPA2,Home, sweet".into()]);
        live.next_label();
        assert!(live.label.is_none());
        live.toggle_recording();
        live.next_label();
        live.next_label();
        for i in 0..20 {
            let line = format!("BLE,1,aabbcc112233,{},127,0,1,,Watch", -60 - i % 3);
            live.step(2.0 + i as f64 / 10.0, vec![line.as_str().into()]);
        }
        let path = live.recorder.as_ref().unwrap().path.clone();
        live.toggle_recording();
        assert!(live.recorder.is_none() && live.notice.contains("Saved"));

        let recording = crate::recording::load(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.windows(6).any(|part| part == b"secret"));
        let (mut replayed, _sent) = app(None);
        replayed.data_dir = folder.clone();
        replayed.replay = Some(Replay::new(recording.packets.clone(), 1.0));
        for (time, packet) in recording.packets {
            replayed.step(time, vec![packet]);
        }
        assert_eq!(replayed.ssid(), Some("Home"));
        assert_eq!(replayed.label.as_deref(), Some("still"));
        assert_eq!(replayed.routers()[0].ssid.as_deref(), Some("Home, sweet"));
        let distance = |app: &App| app.devices()[0].estimate.distance;
        assert!((distance(&live) - distance(&replayed)).abs() < 0.01);
        replayed.toggle_recording();
        assert!(replayed.recorder.is_none());
        replayed.switch_table();
        replayed.bluetooth_view.selected = Some("aabbcc112233".into());
        replayed.calibrate_selected();
        replayed.change_rate(20);
        assert!(replayed.calibrated.is_empty() && !folder.join(CALIBRATION_FILE).exists());
        assert_eq!(replayed.rate_hz, DEFAULT_RATE);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn cycling_keeps_its_order_while_distances_change() {
        let (mut app, _sent) = app(None);
        feed(&mut app, 1.0, "BLE,1,aabbcc000001,-50,127,0,1,,A");
        feed(&mut app, 1.0, "BLE,1,aabbcc000002,-60,127,0,1,,B");
        feed(&mut app, 1.0, "BLE,1,aabbcc000003,-90,127,0,1,,C");
        let selected = |app: &mut App| app.active_view().selected.clone().unwrap();
        app.cycle_distance(1);
        app.cycle_distance(1);
        assert_eq!(selected(&mut app), "aabbcc000002");
        for _ in 0..12 {
            feed(&mut app, 2.0, "BLE,1,aabbcc000002,-30,127,0,1,,B");
        }
        assert_eq!(app.devices()[0].name, "B");
        app.cycle_distance(1);
        assert_eq!(selected(&mut app), "aabbcc000003");
        feed(&mut app, 2.0, "BLE,1,aabbcc000004,-50,127,0,1,,D");
        app.cycle_distance(1);
        assert_eq!(selected(&mut app), "aabbcc000004");
        app.now = 20.0;
        app.cycle_distance(-1);
        assert_eq!(selected(&mut app), "aabbcc000001");
    }

    #[test]
    fn bluetooth_calibration_is_per_device_and_saved() {
        let folder =
            std::env::temp_dir().join(format!("espresense-calibration-{}", std::process::id()));
        let (mut app, _sent) = app(None);
        app.data_dir = folder.clone();
        for i in 0..10 {
            feed(&mut app, i as f64, "BLE,1,aabbcc112233,-80,127,0,1,,Band");
            feed(&mut app, i as f64, "BLE,1,aabbcc112244,-80,127,0,1,004c,");
        }
        let before = app.devices["aabbcc112244"].estimate.distance;
        app.calibrate_selected();
        assert!(app.calibrated.is_empty());
        app.switch_table();
        app.bluetooth_view.selected = Some("aabbcc112233".into());
        app.calibrate_selected();
        assert_near(&app.devices["aabbcc112233"].estimate, 0.9144, 0.15);
        assert_eq!(app.devices["aabbcc112244"].estimate.distance, before);
        assert_eq!(read_calibration(&folder), app.calibrated);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn enrolled_bluetooth_calibration_survives_inspection_name_change() {
        let folder = std::env::temp_dir().join(format!(
            "espresense-enrolled-calibration-{}",
            std::process::id()
        ));
        let (mut app, _sent) = app(None);
        app.data_dir = folder.clone();
        let irk = [0x56; 16];
        app.enroll(EnrolledDevice {
            name: "My sensor".into(),
            irk,
        });
        let mac = crate::irk::generate_rpa(&irk, [0, 1, 2]);
        let advert = format!("BLE,1,{mac},-80,127,1,1,,");
        for i in 0..BLUETOOTH_CALIBRATION_SAMPLES {
            feed(&mut app, i as f64, &advert);
        }
        app.switch_table();
        app.bluetooth_view.selected = Some(mac.clone());
        app.calibrate().unwrap();
        let saved = read_calibration(&folder);
        std::fs::remove_dir_all(folder).unwrap();
        assert_eq!(saved, app.calibrated);
        assert!(saved.contains_key("My sensor"));

        app.inspect();
        feed(&mut app, 20.0, &format!("VALUE,{mac},2a24,53656e736f72"));
        feed(&mut app, 21.0, &advert);
        let device = &app.devices[&mac];
        assert_eq!(device.name, "Sensor");
        assert!(device.is_calibrated);
        assert_near(&device.estimate, CALIBRATION_FEET * METERS_PER_FOOT, 0.15);
    }

    #[test]
    fn inspecting_bluetooth_collects_services_and_names_the_device() {
        let (mut app, sent) = app(None);
        feed(&mut app, 1.0, "BLE,1,aabbcc112233,-60,127,1,1,004c,");
        app.switch_table();
        app.inspect();
        assert_eq!(
            sent.try_iter().last().unwrap(),
            "INSPECT BLE aabbcc112233 1"
        );
        for line in [
            "TRYING,aabbcc112233,1",
            "SERVICE,aabbcc112233,1800",
            "TRYING,aabbcc112233,2",
            "LINKED,aabbcc112233,",
            "SERVICE,aabbcc112233,180a",
            "CHAR,aabbcc112233,2a24,2",
            "SERVICE,ffffffffffff,1800",
            "VALUE,aabbcc112233,2a24,6950686f6e6531352c32",
            "DONE,aabbcc112233,ok",
        ] {
            feed(&mut app, 2.0, line);
        }
        let inspection = app.inspection.as_ref().unwrap();
        assert!(!inspection.is_running);
        assert_eq!(inspection.services.len(), 1);
        assert_eq!(
            inspection.services[0].characteristics,
            [("2a24".to_string(), 2)]
        );
        assert_eq!(app.devices()[0].name, "iPhone15,2");
    }

    #[test]
    fn other_networks_are_joined_before_inspection() {
        let (mut app, sent) = app(Some(("Home".into(), "secret".into())));
        feed(&mut app, 1.0, "EVENT,CONNECTED,192.168.1.9,Home");
        feed(&mut app, 1.0, "AP,20c047aabbcc,11,-70,WPA2,Office");
        app.inspect();
        assert!(!app.inspection.as_ref().unwrap().is_running);
        app.start_join();
        app.password = Some("letmein".into());
        app.finish_join();
        assert_eq!(sent.try_iter().last().unwrap(), "WIFI\tOffice\tletmein");
        feed(&mut app, 2.0, "EVENT,CONNECTED,10.0.0.9,Office");
        app.inspect();
        assert_eq!(
            sent.try_iter().last().unwrap(),
            "INSPECT WIFI 20c047aabbcc router"
        );
    }

    #[test]
    fn hidden_networks_can_be_named_and_joined() {
        let (mut app, sent) = app(None);
        feed(&mut app, 1.0, "AP,225544aabbcc,11,-80,WPA2,");
        feed(
            &mut app,
            1.0,
            "WDEV,1,649a63aabbcc,-90,11,C,225544aabbcc,4,1000,200,1,1",
        );
        feed(
            &mut app,
            2.0,
            "WDEV,1,649a63aabbcc,-90,11,C,225544aabbcc,6,3000,0,1,1",
        );
        let ring = &app.wifi_devices["649a63aabbcc"];
        assert_eq!((ring.traffic.sent, ring.traffic.received), (4000, 200));
        assert_eq!(ring.traffic.per_second(2.0, 10.0), (1.0, 400.0, 20.0));
        app.wifi_view.selected = Some("649a63aabbcc".into());
        app.inspect();
        app.start_join();
        app.network_name = Some("Attic".into());
        app.finish_network_name();
        app.password = Some("letmein".into());
        app.finish_join();
        assert_eq!(sent.try_iter().last().unwrap(), "WIFI\tAttic\tletmein");
        feed(&mut app, 3.0, "EVENT,CONNECTED,10.0.0.9,Attic");
        feed(&mut app, 3.0, "AP,225544aabbcc,11,-80,WPA2,");
        app.inspect();
        assert_eq!(
            sent.try_iter().last().unwrap(),
            "INSPECT WIFI 649a63aabbcc device"
        );
    }

    #[test]
    fn devices_stay_listed_while_a_connection_pauses_scanning() {
        let (mut app, _sent) = app(None);
        feed(&mut app, 1.0, "BLE,1,aabbcc112233,-60,127,1,1,004c,");
        app.switch_table();
        app.inspect();
        for second in 2..95 {
            app.now = second as f64;
            app.refresh();
        }
        assert_eq!(app.devices().len(), 1);
        feed(&mut app, 95.0, "DONE,ffffffffffff,busy");
        assert!(app.connecting.is_some());
        feed(&mut app, 95.0, "DONE,aabbcc112233,no answer");
        assert!(app.connecting.is_none());
        app.refresh();
        assert_eq!(app.devices().len(), 1);
        app.now = 160.0;
        app.refresh();
        assert!(app.devices().is_empty());
    }

    #[test]
    fn unscanned_routers_are_not_called_hidden() {
        let (mut app, _sent) = app(None);
        feed(
            &mut app,
            1.0,
            "WDEV,1,20c047aabbcc,-70,11,B,20c047aabbcc,1,100,50,1,1",
        );
        assert!(app
            .wifi_label(app.routers()[0])
            .starts_with("(name unknown)"));
        app.inspect();
        assert!(app.inspection.as_ref().unwrap().joinable.is_none());
        feed(&mut app, 1.0, "AP,20c047aabbcc,11,-70,WPA2,");
        assert!(app.wifi_label(app.routers()[0]).starts_with("(hidden)"));
    }

    #[test]
    fn wearables_on_the_body_are_not_placed_across_the_house() {
        let (mut app, _sent) = app(None);
        for (i, rssi) in [-71, -95, -73, -88, -71, -72, -94, -75]
            .into_iter()
            .enumerate()
        {
            feed(
                &mut app,
                i as f64,
                &format!("BLE,1,daaabbccddee,{rssi},127,1,1,,WHOOP 0000000001"),
            );
        }
        let device = app.devices()[0];
        assert_eq!(device.kind(), "WHOOP");
        assert!(device.estimate.distance / METERS_PER_FOOT < 4.0);
    }
}
