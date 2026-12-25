use ratatui::{prelude::*, widgets::*};
use std::collections::HashMap;

use crate::app::{
    ActiveTable, App, Inspection, Status, Zone, DEVICE_TIMEOUT, METERS_PER_FOOT, MOTION_THRESHOLD,
    PRESENCE_HOLD, ROOM_FEET, SMALL_THRESHOLD, TEMPERATURE_CHECKS, TRAFFIC_HISTORY,
};
use crate::broadcast::Owner;
use crate::protocol::{
    active_subcarriers, is_guard, Health, Queue, RateLimit, Workload, SUBCARRIERS,
};
use crate::services;
use crate::signal::{mean, median, Estimate, Rssi, WATERFALL_STEP};
use crate::source::BAUD;
use crate::vendors;
use crate::view::View;

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const MAX_FEET: f32 = 200.0;
const MIN_NAME_WIDTH: u16 = 12;
const FULL_HEIGHT: u16 = 51;
const SIDE_WIDTH: u16 = 34;
const MIN_WIDTH_BESIDE_SIDE: u16 = 77;
const ROOMY_WIDTH_BESIDE_SIDE: u16 = 89;

const WATERFALL_LABEL: u16 = 6;
const HEALTH_WIDTH: u16 = 54;
const HEALTH_HEIGHT: u16 = 22;
const HEALTH_TIMEOUT: f64 = 3.0;
const WEAKER: [u8; 6] = [233, 17, 18, 20, 27, 45];
const STRONGER: [u8; 6] = [233, 52, 88, 160, 208, 226];
const CHANGE_PER_COLOR: f32 = 0.06;
const LOW_MEMORY: u32 = 20_000;
const BUSY_PERCENT: u32 = 92;

pub fn draw(frame: &mut Frame, app: &App) {
    if app.show_signals {
        draw_signals(frame, app);
    } else {
        draw_dashboard(frame, app);
    }
}

fn draw_signals(frame: &mut Frame, app: &App) {
    let [banner, body, footer] = Layout::vertical([
        Constraint::Length(8),
        Constraint::Fill(1),
        Constraint::Length(2),
    ])
    .areas(frame.area());
    let smallest_waterfall = SUBCARRIERS as u16 + WATERFALL_LABEL + 4;
    let [waterfall, health] = if body.width > smallest_waterfall + HEALTH_WIDTH {
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(HEALTH_WIDTH)])
            .spacing(1)
            .areas(body)
    } else {
        let height = if body.height >= HEALTH_HEIGHT + 8 {
            HEALTH_HEIGHT
        } else {
            body.height / 2
        };
        Layout::vertical([Constraint::Fill(1), Constraint::Length(height)]).areas(body)
    };
    draw_banner(frame, banner, app);
    draw_waterfall(frame, waterfall, app);
    draw_health(frame, health, app);
    let keys =
        "v dashboard · b Wi-Fi focus · r record · s scan · [ ] sensitivity · +/- rate · q quit";
    let lines = vec![
        notice(app, vec![app.notice.as_str().cyan()]),
        keys.dim().into(),
    ];
    frame.render_widget(Paragraph::new(lines).centered(), footer);
}

fn change_color(subcarrier: usize, change: Option<f32>) -> Color {
    let Some(change) = change.filter(|change| !is_guard(subcarrier) && !change.is_nan()) else {
        return Color::Reset;
    };
    let colors = if change < 0.0 { WEAKER } else { STRONGER };
    let level = (change.abs() / CHANGE_PER_COLOR) as usize;
    Color::Indexed(colors[level.min(colors.len() - 1)])
}

fn draw_waterfall(frame: &mut Frame, area: Rect, app: &App) {
    let block = panel("CSI Waterfall · change from usual, newest at the top");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if !app.waterfall.has_data() {
        frame.render_widget(
            "Waiting for CSI. Join a 2.4 GHz network with --ssid.".dim(),
            inner,
        );
        return;
    }
    let height = inner.height.saturating_sub(2) as usize;
    let scale = (inner.width.saturating_sub(WATERFALL_LABEL) as usize / SUBCARRIERS).clamp(1, 3);
    let rows = app.waterfall.changes(2 * height);
    let color =
        |row: usize, k: usize| change_color(k, rows.get(row).copied().flatten().map(|row| row[k]));
    let mut lines: Vec<Line> = (0..height)
        .map(|y| {
            let label = match y {
                0 => "now".into(),
                y if y % 4 == 0 => format!("-{:.0}s", (2 * y) as f64 * WATERFALL_STEP),
                _ => String::new(),
            };
            let cells = (0..SUBCARRIERS).map(|k| {
                let (upper, lower) = (color(2 * y, k), color(2 * y + 1, k));
                let (half, style) = match (upper, lower) {
                    (Color::Reset, Color::Reset) => (" ", Style::new()),
                    (Color::Reset, _) => ("▄", Style::new().fg(lower)),
                    _ => ("▀", Style::new().fg(upper).bg(lower)),
                };
                Span::styled(half.repeat(scale), style)
            });
            std::iter::once(format!("{label:<6}").dim())
                .chain(cells)
                .collect()
        })
        .collect();
    let axis: String = (0..SUBCARRIERS)
        .step_by(8)
        .map(|k| format!("{k:<width$}", width = 8 * scale))
        .collect();
    lines.push(format!("      {axis}").dim().into());
    let swatch = |color: &u8| Span::styled("██", Color::Indexed(*color));
    lines.push(
        std::iter::once("      weaker ".dim())
            .chain(WEAKER.iter().rev().map(swatch))
            .chain(STRONGER.iter().skip(1).map(swatch))
            .chain([" stronger · blank = no data".dim()])
            .collect(),
    );
    frame.render_widget(Paragraph::new(lines), inner);
}

fn uptime(ms: u32) -> String {
    let seconds = ms / 1000;
    let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
    if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m {}s", seconds % 60)
    }
}

fn warn_if(text: String, is_bad: bool) -> Line<'static> {
    if is_bad {
        text.yellow().bold().into()
    } else {
        text.into()
    }
}

fn csi_rate(app: &App) -> Line<'static> {
    format!(
        "{:.0} received · {} asked",
        app.csi_per_second(),
        app.board_rate()
    )
    .into()
}

fn rate_limit(workload: Option<&Workload>) -> &'static str {
    match workload.map(|workload| workload.limit) {
        Some(RateLimit::Board) => "board is busy",
        Some(RateLimit::Air) => "Wi-Fi is full",
        _ => "none",
    }
}

fn core_load(workload: &Workload) -> Line<'static> {
    let [radio, app] = workload.core_percent;
    warn_if(format!("{radio}% · {app}%"), radio.max(app) > BUSY_PERCENT)
}

fn missing_temperature(app: &App) -> &'static str {
    if app.health.len() < TEMPERATURE_CHECKS {
        "checking"
    } else {
        "no working sensor"
    }
}

fn draw_health_summary(frame: &mut Frame, area: Rect, app: &App) {
    let title = "ESP32 Health · v for more";
    let (Some((_, first)), Some((time, health))) = (app.health.front(), app.health.back()) else {
        let text = "No health reports yet. If this stays, update the board: pio run -t upload";
        let waiting = Paragraph::new(text.dim())
            .wrap(Wrap { trim: true })
            .block(panel(title));
        frame.render_widget(waiting, area);
        return;
    };
    let is_late = app.now - time > HEALTH_TIMEOUT;
    let lost = |h: &Health| h.csi.dropped + h.bluetooth.dropped + h.wifi.dropped;
    let recently_lost = lost(health).saturating_sub(lost(first));
    let temperature = if app.has_temperature {
        let celsius = health.temperature;
        format!("~{celsius:.0}°C · {:.0}°F", celsius * 1.8 + 32.0).into()
    } else {
        missing_temperature(app).dim().into()
    };
    let pairs = vec![
        ("Chip temp", temperature),
        (
            "Free memory",
            warn_if(
                format!("{} KB", health.free_memory / 1024),
                health.lowest_memory < LOW_MEMORY,
            ),
        ),
        (
            "Uptime",
            if is_late {
                warn_if(format!("silent for {:.0}s", app.now - time), true)
            } else {
                uptime(health.uptime_ms).into()
            },
        ),
        (
            "Lost readings",
            warn_if(format!("{recently_lost} in 60s"), recently_lost > 0),
        ),
        match &health.workload {
            Some(workload) => ("CPU load", core_load(workload)),
            None => (
                "Slowest loop",
                format!("{} ms", health.slowest_loop_ms).into(),
            ),
        },
    ];
    draw_pairs(frame, area, title, pairs);
}

fn draw_health(frame: &mut Frame, area: Rect, app: &App) {
    let title = "Firmware Health";
    let (Some((_, first)), Some((time, health))) = (app.health.front(), app.health.back()) else {
        let text = "No health reports yet. If other data is arriving, the board needs the new software: pio run -t upload";
        let waiting = Paragraph::new(text.dim())
            .wrap(Wrap { trim: true })
            .block(panel(title));
        frame.render_widget(waiting, area);
        return;
    };
    let age = app.now - time;
    let temperatures: Vec<f32> = app.health.iter().map(|(_, h)| h.temperature).collect();
    let is_stuck = !app.has_temperature;
    let celsius = health.temperature;
    let temperature = if is_stuck {
        missing_temperature(app).dim().into()
    } else {
        format!(
            "~{celsius:.0}°C · {:.0}°F, uncalibrated",
            celsius * 1.8 + 32.0
        )
        .into()
    };
    let trend = if is_stuck {
        String::new()
    } else {
        let averages: Vec<f32> = temperatures
            .chunks(temperatures.len().div_ceil(20))
            .map(mean)
            .collect();
        sparkline(&averages, 20)
    };
    let kilobytes = |bytes: u32| format!("{} KB", bytes / 1024);
    let queue = |now: &Queue, before: &Queue| {
        let recent = now.dropped.saturating_sub(before.dropped);
        let text = format!(
            "{}/{} · lost {} ({recent} in 60s)",
            now.peak, now.size, now.dropped
        );
        warn_if(text, recent > 0)
    };
    let timing = if health.csi_gap_us > 0.0 {
        format!(
            "every {:.1} ms ± {:.1}",
            health.csi_gap_us / 1000.0,
            health.csi_jitter_us / 1000.0
        )
        .into()
    } else {
        "no CSI".dim().into()
    };
    let serial = app.serial_bytes_per_second();
    let serial_percent = serial / (BAUD as f64 / 10.0) * 100.0;
    let used =
        100u64.saturating_sub(100 * health.free_memory as u64 / health.total_memory.max(1) as u64);
    let pairs = vec![
        (
            "Last report",
            warn_if(format!("{age:.0}s ago"), age > HEALTH_TIMEOUT),
        ),
        ("CSI queue", queue(&health.csi, &first.csi)),
        ("BLE queue", queue(&health.bluetooth, &first.bluetooth)),
        ("Wi-Fi queue", queue(&health.wifi, &first.wifi)),
        ("Chip temperature", temperature),
        ("Temperature, 60s", trend.into()),
        ("Uptime", uptime(health.uptime_ms).into()),
        (
            "Last restart",
            warn_if(
                health.reset.clone(),
                matches!(health.reset.as_str(), "crash" | "watchdog" | "low voltage"),
            ),
        ),
        ("CPU clock", format!("{} MHz", health.cpu_mhz).into()),
        (
            "Free memory",
            format!("{} · {used}% used", kilobytes(health.free_memory)).into(),
        ),
        (
            "Lowest free memory",
            warn_if(
                kilobytes(health.lowest_memory),
                health.lowest_memory < LOW_MEMORY,
            ),
        ),
        ("Largest free block", kilobytes(health.largest_block).into()),
        (
            "Main loop free stack",
            format!("{} bytes", health.free_stack).into(),
        ),
        (
            "Slowest loop",
            format!("{} ms", health.slowest_loop_ms).into(),
        ),
        (
            "CPU load, 2 cores",
            health
                .workload
                .as_ref()
                .map_or("needs new software".into(), core_load),
        ),
        ("CSI rate", csi_rate(app)),
        (
            "CSI rate held by",
            rate_limit(health.workload.as_ref()).into(),
        ),
        ("CSI timing", timing),
        (
            "USB serial",
            warn_if(
                format!("{}/s · {serial_percent:.0}% full", data_size(serial)),
                serial_percent >= 85.0,
            ),
        ),
        ("Unreadable lines", app.unreadable_lines.to_string().into()),
    ];
    let title = if area.height < HEALTH_HEIGHT {
        "Firmware Health · make the window taller for more"
    } else {
        title
    };
    draw_pairs(frame, area, title, pairs);
}

fn draw_dashboard(frame: &mut Frame, app: &App) {
    let show_radar = frame.area().height >= FULL_HEIGHT;
    let [banner, stats, radar_row, tables, footer] = Layout::vertical([
        Constraint::Length(8),
        Constraint::Length(17),
        Constraint::Length(if show_radar { 17 } else { 0 }),
        Constraint::Min(7),
        Constraint::Length(2),
    ])
    .areas(frame.area());
    let [wifi, right] = Layout::horizontal([Constraint::Percentage(33), Constraint::Fill(1)])
        .spacing(1)
        .areas(stats);
    let show_side = right.width > MIN_WIDTH_BESIDE_SIDE + SIDE_WIDTH;
    let side_width = right
        .width
        .saturating_sub(ROOMY_WIDTH_BESIDE_SIDE + 1)
        .clamp(SIDE_WIDTH, 48);
    let [right, side] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(if show_side { side_width } else { 0 }),
    ])
    .spacing(show_side as u16)
    .areas(right);
    let [scores, subcarriers] =
        Layout::vertical([Constraint::Length(10), Constraint::Fill(1)]).areas(right);
    let [motion, bluetooth] = Layout::horizontal([Constraint::Fill(1); 2])
        .spacing(1)
        .areas(scores);
    let [wifi_table, bluetooth_table] = Layout::horizontal([Constraint::Fill(1); 2])
        .spacing(1)
        .areas(tables);

    draw_banner(frame, banner, app);
    draw_wifi(frame, wifi, app);
    draw_bluetooth(frame, bluetooth, app);
    draw_motion(frame, motion, app);
    draw_subcarriers(frame, subcarriers, app);
    let wifi: Vec<Ranged> = app
        .wifi_devices()
        .into_iter()
        .map(|d| Ranged {
            mac: &d.mac,
            label: app.wifi_label(d),
            estimate: &d.estimate,
            style: wifi_style(d.is_router),
            is_selected: is_selected(app, ActiveTable::Wifi, &d.mac),
        })
        .collect();
    let bluetooth: Vec<Ranged> = app
        .devices()
        .into_iter()
        .map(|d| Ranged {
            mac: &d.mac,
            label: d.label(),
            estimate: &d.estimate,
            style: Style::new().magenta(),
            is_selected: is_selected(app, ActiveTable::Bluetooth, &d.mac),
        })
        .collect();
    if show_radar {
        let [wifi_ranges, activity, bluetooth_ranges] =
            Layout::horizontal([Constraint::Fill(1); 3])
                .spacing(1)
                .areas(radar_row);
        draw_ranges(frame, wifi_ranges, "Wi-Fi Distance · 80% range", &wifi);
        draw_activity(frame, activity, app);
        let title = "Bluetooth Distance · 80% range";
        draw_ranges(frame, bluetooth_ranges, title, &bluetooth);
    }
    if show_side {
        let [health, ranges] =
            Layout::vertical([Constraint::Length(7), Constraint::Fill(1)]).areas(side);
        draw_health_summary(frame, health, app);
        let mut nearest: Vec<Ranged> = wifi.into_iter().chain(bluetooth).collect();
        nearest.sort_by(|a, b| {
            a.estimate
                .distance
                .total_cmp(&b.estimate.distance)
                .then_with(|| a.mac.cmp(b.mac))
        });
        draw_ranges(frame, ranges, "Distance from ESP32 · ←→", &nearest);
    }
    draw_wifi_table(frame, wifi_table, app);
    draw_bluetooth_table(frame, bluetooth_table, app);
    draw_footer(frame, footer, app, show_radar, show_side);
    if let Some(inspection) = &app.inspection {
        draw_inspection(frame, app, inspection);
    }
}

fn panel(title: &str) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .title(Line::from(format!(" {title} ")).centered())
        .padding(Padding::horizontal(1))
}

fn gauge(score: u8, width: usize) -> Vec<Span<'static>> {
    let filled = (score as f32 / 100.0 * width as f32).round() as usize;
    let color = match score {
        50.. => Color::Red,
        25.. => Color::Yellow,
        _ => Color::Green,
    };
    vec![
        "█".repeat(filled).fg(color),
        "░".repeat(width - filled).dim(),
        format!(" {score:>3}/100").dim(),
    ]
}

fn block_for(fraction: f32) -> char {
    BLOCKS[(fraction.clamp(0.0, 1.0) * 7.0).round() as usize]
}

fn sparkline(values: &[f32], width: usize) -> String {
    let values = &values[values.len().saturating_sub(width)..];
    let low = values.iter().copied().fold(f32::MAX, f32::min);
    let high = values.iter().copied().fold(f32::MIN, f32::max);
    values
        .iter()
        .map(|v| {
            if high > low {
                block_for((v - low) / (high - low))
            } else {
                BLOCKS[0]
            }
        })
        .collect()
}

fn wifi_style(is_router: bool) -> Style {
    if is_router {
        Style::new().cyan()
    } else {
        Style::new().light_green()
    }
}

fn zone_style(zone: Zone) -> Style {
    match zone {
        Zone::Immediate => Style::new().light_green().bold(),
        Zone::Near => Style::new().yellow(),
        Zone::Room => Style::new().cyan(),
        Zone::Far => Style::new().dim(),
    }
}

fn zone_name(zone: Zone) -> &'static str {
    match zone {
        Zone::Immediate => "IMMEDIATE",
        Zone::Near => "NEAR",
        Zone::Room => "ROOM",
        Zone::Far => "FAR",
    }
}

fn feet_and_inches(meters: f32) -> String {
    let feet = meters / METERS_PER_FOOT;
    if feet >= MAX_FEET {
        return format!("{MAX_FEET:.0}'+");
    }
    let inches = (feet * 12.0).round() as u32;
    format!("{}'{}\"", inches / 12, inches % 12)
}

fn range(estimate: &Estimate) -> String {
    let (nearest, farthest) = (
        estimate.nearest / METERS_PER_FOOT,
        estimate.farthest / METERS_PER_FOOT,
    );
    if farthest < 10.0 {
        format!(
            "{}-{}",
            feet_and_inches(estimate.nearest),
            feet_and_inches(estimate.farthest)
        )
    } else {
        format!("{nearest:.0}'-{:.0}'", farthest.min(999.0))
    }
}

fn data_size(bytes: f64) -> String {
    match bytes {
        b if b >= 1_000_000.0 => format!("{:.1} MB", b / 1_000_000.0),
        b if b >= 1_000.0 => format!("{:.1} KB", b / 1_000.0),
        b => format!("{b:.0} B"),
    }
}

fn trend(rssi: &Rssi) -> Span<'static> {
    match rssi.trend() {
        t if t >= 2.5 => "▲ closer".green(),
        t if t <= -2.5 => "▼ away".red(),
        _ => "• steady".dim(),
    }
}

fn draw_pairs<'a>(frame: &mut Frame, area: Rect, title: &'a str, pairs: Vec<(&'a str, Line<'a>)>) {
    let label_width = pairs
        .iter()
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0) as u16;
    let rows = pairs
        .into_iter()
        .map(|(label, value)| Row::new([Line::styled(label, value.style), value.right_aligned()]));
    let table = Table::new(rows, [Constraint::Length(label_width), Constraint::Fill(1)])
        .block(panel(title));
    frame.render_widget(table, area);
}

fn draw_banner(frame: &mut Frame, area: Rect, app: &App) {
    let presence = &app.presence;
    let quiet_for = app.last_motion.map(|time| app.now - time);
    let (status, meaning) = match presence.status {
        Status::Motion => (
            "MOTION DETECTED".red().bold(),
            format!("Something is moving: the score is {MOTION_THRESHOLD} or higher"),
        ),
        Status::Small => (
            "SMALL MOVEMENT".yellow().bold(),
            "Something small is moving, such as someone shifting or using their hands".into(),
        ),
        Status::Present => (
            "PRESENT (STILL)".green().bold(),
            format!(
                "Motion stopped {:.0}s ago. Changes to EMPTY / QUIET after {PRESENCE_HOLD:.0}s without motion",
                quiet_for.unwrap_or(0.0)
            ),
        ),
        Status::Quiet => (
            "EMPTY / QUIET".blue().bold(),
            match quiet_for {
                Some(seconds) => format!("No motion for {seconds:.0}s. Empty, or someone is very still"),
                None => "No motion since the app started. Empty, or someone is very still".into(),
            },
        ),
        Status::Waiting => {
            ("WAITING FOR DATA".yellow().bold(), "Nothing received from the ESP32 in the last 3s".into())
        }
    };
    let inputs = if presence.has_csi {
        format!(
            "Wi-Fi pattern is changing {:.1}x its usual amount · CSI {} · Bluetooth {} · sensitivity {} of 10",
            app.sensor.times_usual, presence.csi, presence.bluetooth, app.sensitivity
        )
    } else {
        format!(
            "No CSI, so score = higher of Wi-Fi traffic ({}) and Bluetooth ({}), smoothed",
            presence.traffic, presence.bluetooth
        )
    };
    let nearby = app
        .devices()
        .iter()
        .filter(|d| d.zone() != Zone::Far && app.now - d.rssi.last_seen <= DEVICE_TIMEOUT)
        .count();
    let telemetry = format!(
        "Last 60s: peak {}, moving {}% of the time · CSI {:.0}/s · {nearby} devices within {ROOM_FEET:.0} feet · up {:.0}s",
        app.peak_motion(),
        app.moving_percent(),
        app.csi_per_second(),
        app.now
    );
    let scale = if presence.has_csi {
        format!("under {SMALL_THRESHOLD} = still · {SMALL_THRESHOLD}+ = small movement · {MOTION_THRESHOLD}+ = moving · not a % chance")
    } else {
        format!(
            "{MOTION_THRESHOLD}+ = moving · small movements need Wi-Fi readings · not a % chance"
        )
    };
    let lines = vec![
        Line::from(status),
        Line::from(meaning),
        Line::from(threshold_gauge(presence.fused, presence.has_csi, 40)),
        Line::from(scale.dim()),
        Line::from(inputs),
        Line::from(telemetry.dim()),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .centered()
            .block(panel("Presence & motion")),
        area,
    );
}

fn threshold_gauge(score: u8, shows_small: bool, width: usize) -> Vec<Span<'static>> {
    let threshold = MOTION_THRESHOLD as usize * width / 100;
    let small = SMALL_THRESHOLD as usize * width / 100;
    let mut spans = vec!["0 ".dim()];
    let filled = (score as f32 / 100.0 * width as f32).round() as usize;
    let color = if score >= MOTION_THRESHOLD {
        Color::Red
    } else if shows_small && score >= SMALL_THRESHOLD {
        Color::Yellow
    } else {
        Color::Green
    };
    for cell in 0..width {
        if cell == threshold || (shows_small && cell == small) {
            spans.push("┃".yellow());
        }
        spans.push(if cell < filled {
            "█".fg(color)
        } else {
            "░".dim()
        });
    }
    spans.push(" 100".dim());
    spans.push(format!("   score {score}").bold());
    spans
}

fn draw_wifi(frame: &mut Frame, area: Rect, app: &App) {
    let dbm = |value: Option<i32>| {
        value
            .filter(|v| *v > -127)
            .map_or("waiting".into(), |v| format!("{v} dBm"))
    };
    let live = app.live.back().map(|(_, live)| live);
    let csi = app.csi.back().map(|(_, csi)| csi);
    let second = app.live_within(1.0);
    let packets: u32 = second.iter().map(|s| s.packets).sum();
    let observed: Vec<f32> = second
        .iter()
        .filter(|s| s.packets > 0)
        .map(|s| s.average_rssi as f32)
        .collect();
    let routers = app.routers();
    let closest = routers.first().map_or("none".into(), |r| {
        format!(
            "{} · {}",
            app.wifi_label(r),
            feet_and_inches(r.estimate.distance)
        )
    });
    let channel = live.map_or("waiting".into(), |s| match s.channel {
        14 => "ch 14 · 2484 MHz".to_string(),
        c => format!("ch {c} · {} MHz", 2407 + 5 * c as u32),
    });
    let pairs = vec![
        ("Wi-Fi SSID", app.ssid().unwrap_or("not joined").into()),
        ("Status", app.link.as_str().into()),
        ("IP address", app.ip.as_deref().unwrap_or("none").into()),
        ("Channel · MHz", channel.into()),
        (
            "Packets/sec",
            format!("{packets} · peak {}", app.peak_packets).into(),
        ),
        ("Total packets", app.total_packets.to_string().into()),
        ("AP RSSI", dbm(live.map(|s| s.router_rssi)).into()),
        (
            "Observed RSSI",
            dbm((!observed.is_empty()).then(|| mean(&observed) as i32)).into(),
        ),
        (
            "CSI rate",
            Line::from(format!(
                "{:.0} received · {} asked",
                app.csi_per_second(),
                app.board_rate()
            ))
            .light_yellow()
            .bold(),
        ),
        ("CSI noise floor", dbm(csi.map(|c| c.noise_floor)).into()),
        (
            "CSI SNR",
            csi.map_or("waiting".into(), |c| {
                format!("{} dB", c.rssi - c.noise_floor)
            })
            .into(),
        ),
        ("CSI change", format!("{}/100", app.presence.csi).into()),
        (
            "Routers / clients",
            format!(
                "{} / {}",
                routers.len(),
                app.wifi_devices().len() - routers.len()
            )
            .into(),
        ),
        ("Closest AP", closest.into()),
    ];
    draw_pairs(frame, area, "Wi-Fi & CSI Stats", pairs);
}

fn draw_bluetooth(frame: &mut Frame, area: Rect, app: &App) {
    let devices = app.devices();
    let distances: Vec<f32> = devices.iter().map(|d| d.estimate.distance).collect();
    let or_none = |value: Option<f32>| value.map_or("none".into(), feet_and_inches);
    let [immediate, near, room, far] =
        Zone::ALL.map(|zone| devices.iter().filter(|d| d.zone() == zone).count());
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for device in &devices {
        *counts
            .entry(device.vendor().unwrap_or("unknown"))
            .or_default() += 1;
    }
    let mut vendors: Vec<_> = counts.into_iter().collect();
    vendors.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let vendors: Vec<String> = vendors
        .iter()
        .take(2)
        .map(|(name, count)| format!("{name} {count}"))
        .collect();
    let pairs = vec![
        ("Active devices", devices.len().to_string().into()),
        ("Session unique", app.unique_devices().to_string().into()),
        (
            "Adverts/sec",
            format!("{:.1}", app.adverts_per_second(5.0)).into(),
        ),
        ("Closest", or_none(distances.first().copied()).into()),
        (
            "Median distance",
            or_none((!distances.is_empty()).then(|| median(&distances))).into(),
        ),
        (
            "Imm/Near/Room/Far",
            format!("{immediate} / {near} / {room} / {far}").into(),
        ),
        (
            "Moving devices",
            devices
                .iter()
                .filter(|d| d.rssi.is_moving())
                .count()
                .to_string()
                .into(),
        ),
        ("Top vendors", vendors.join(" · ").into()),
    ];
    draw_pairs(
        frame,
        area,
        if app.bluetooth_paused {
            "Bluetooth Stats · paused"
        } else {
            "Bluetooth (BLE) Stats"
        },
        pairs,
    );
}

fn draw_motion(frame: &mut Frame, area: Rect, app: &App) {
    let presence = &app.presence;
    let history: Vec<f32> = app
        .motion_history
        .iter()
        .map(|(_, score, _)| *score as f32)
        .collect();
    let width = area.width.saturating_sub(19) as usize;
    let pairs = vec![
        ("Fused Motion", gauge(presence.fused, 12).into()),
        ("Wi-Fi CSI", gauge(presence.csi, 12).into()),
        ("Wi-Fi Traffic", gauge(presence.traffic, 12).into()),
        ("BLE Activity", gauge(presence.bluetooth, 12).into()),
        ("Motion History", sparkline(&history, width).into()),
        ("New BLE (10s)", app.arrivals().to_string().into()),
    ];
    draw_pairs(frame, area, "Motion & Presence Scores", pairs);
}

fn draw_subcarriers(frame: &mut Frame, area: Rect, app: &App) {
    let block = panel("64 Subcarriers · 52 active, 12 guard/null (gray)");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some((_, csi)) = app.csi.back() else {
        frame.render_widget(
            "Waiting for CSI. Join a 2.4 GHz network with --ssid.".dim(),
            inner,
        );
        return;
    };
    let [chart, summary] = Layout::horizontal([
        Constraint::Length(SUBCARRIERS as u16 + 6),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let peak = active_subcarriers()
        .map(|k| csi.amplitudes[k])
        .fold(1.0, f32::max);
    let height = chart.height.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = (0..height)
        .rev()
        .map(|row| {
            let label = if row + 1 == height {
                "Amp   "
            } else {
                "      "
            };
            let bars = (0..SUBCARRIERS).map(|k| {
                let level = csi.amplitudes[k] / peak * height as f32 - row as f32;
                let bar = if level <= 0.0 && row > 0 {
                    ' '
                } else {
                    block_for(level)
                };
                Span::styled(
                    bar.to_string(),
                    if is_guard(k) {
                        Color::DarkGray
                    } else {
                        Color::Cyan
                    },
                )
            });
            std::iter::once(label.dim()).chain(bars).collect()
        })
        .collect();
    let phases = (0..SUBCARRIERS).map(|k| {
        let fraction = (csi.phases[k] / std::f32::consts::PI + 1.0) / 2.0;
        let color = if is_guard(k) {
            Color::DarkGray
        } else {
            Color::Magenta
        };
        Span::styled(block_for(fraction).to_string(), color)
    });
    lines.push(std::iter::once("Phase ".dim()).chain(phases).collect());
    let axis: String = (0..SUBCARRIERS)
        .step_by(8)
        .map(|k| format!("{k:<8}"))
        .collect();
    lines.push(format!("      {axis}").dim().into());
    frame.render_widget(Paragraph::new(lines), chart);

    if summary.width < 14 {
        return;
    }
    let amplitude = |k: &usize| csi.amplitudes[*k];
    let strongest = active_subcarriers()
        .max_by(|a, b| amplitude(a).total_cmp(&amplitude(b)))
        .unwrap_or(0);
    let weakest = active_subcarriers()
        .filter(|&k| csi.amplitudes[k] > 0.0)
        .min_by(|a, b| amplitude(a).total_cmp(&amplitude(b)))
        .unwrap_or(0);
    let average = mean(
        &active_subcarriers()
            .map(|k| csi.amplitudes[k])
            .collect::<Vec<_>>(),
    );
    let lines = vec![
        Line::from(format!("Mean {average:.1}")),
        Line::from(format!("Max #{strongest} {:.1}", amplitude(&strongest))),
        Line::from(format!("Min #{weakest} {:.1}", amplitude(&weakest))),
    ];
    frame.render_widget(Paragraph::new(lines).right_aligned(), summary);
}

struct Ranged<'a> {
    mac: &'a str,
    label: String,
    estimate: &'a Estimate,
    style: Style,
    is_selected: bool,
}

fn is_selected(app: &App, table: ActiveTable, mac: &str) -> bool {
    let view = match table {
        ActiveTable::Wifi => &app.wifi_view,
        ActiveTable::Bluetooth => &app.bluetooth_view,
    };
    app.active == table && view.selected.as_deref() == Some(mac)
}

fn range_position(meters: f32, width: usize) -> usize {
    let fraction = (meters / METERS_PER_FOOT).max(1.0).ln() / MAX_FEET.ln();
    ((fraction * (width - 1) as f32).round() as usize).min(width - 1)
}

fn draw_ranges(frame: &mut Frame, area: Rect, title: &str, devices: &[Ranged]) {
    let block = panel(title);
    let inner = block.inner(area);
    let inner_width = inner.width as usize;
    let label_width = if inner_width < 46 {
        9
    } else {
        inner_width * 2 / 5
    };
    let width = inner_width.saturating_sub(label_width + 9).max(8);
    let mut scale = vec![' '; width];
    for feet in [1.0, 10.0, 100.0] {
        let label = format!("{feet:.0}'");
        let start = range_position(feet * METERS_PER_FOOT, width).min(width - label.len());
        scale.splice(start..start + label.len(), label.chars());
    }
    let scale: String = scale.into_iter().collect();
    let mut lines = vec![Line::from(vec![
        format!("{:<label_width$} ", "[ESP32]").cyan().bold(),
        scale.dim(),
    ])];
    let rows = (inner.height as usize).saturating_sub(1);
    let shown = if devices.len() > rows {
        rows.saturating_sub(1)
    } else {
        devices.len()
    };
    let selected = devices.iter().position(|device| device.is_selected);
    let offset = selected
        .unwrap_or(0)
        .saturating_sub(shown / 2)
        .min(devices.len() - shown);
    lines.extend(devices.iter().skip(offset).take(shown).map(|device| {
        let at = |meters| range_position(meters, width);
        let estimate = device.estimate;
        let (from, middle, to) = (
            at(estimate.nearest),
            at(estimate.distance),
            at(estimate.farthest),
        );
        let label: String = device.label.chars().take(label_width).collect();
        let (marker, style) = if device.is_selected {
            ("◉", Style::new().yellow().bold())
        } else {
            ("●", device.style)
        };
        Line::from(vec![
            Span::styled(
                format!("{label:<label_width$} "),
                if device.is_selected {
                    style
                } else {
                    Style::new()
                },
            ),
            "·".repeat(from).dim(),
            Span::styled("━".repeat(middle - from), style),
            Span::styled(marker, style),
            Span::styled("━".repeat(to - middle), style),
            "·".repeat(width - 1 - to).dim(),
            format!(" {:>7}", feet_and_inches(estimate.distance)).into(),
        ])
    }));
    if devices.is_empty() {
        lines.push("nothing in range yet".dim().into());
    } else if shown < devices.len() {
        let text = match selected {
            Some(index) => format!("{} of {}", index + 1, devices.len()),
            None => format!("+{} farther away", devices.len() - shown),
        };
        lines.push(text.dim().into());
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_activity(frame: &mut Frame, area: Rect, app: &App) {
    let width = area.width.saturating_sub(4) as usize;
    let rates: Vec<f32> = app
        .live
        .iter()
        .map(|(_, s)| s.packets as f32 * 10.0)
        .collect();
    let levels: Vec<f32> = app
        .live
        .iter()
        .filter(|(_, s)| s.packets > 0)
        .map(|(_, s)| s.average_rssi as f32)
        .collect();
    let energy: Vec<f32> = app.energy.iter().copied().collect();
    let mut buckets = vec![0.0; width.max(1)];
    for time in &app.adverts {
        let age = ((app.now - time) / 30.0 * buckets.len() as f64) as usize;
        let last = buckets.len() - 1;
        buckets[last - age.min(last)] += 1.0;
    }
    let summary = |values: &[f32], unit: &str| match values.last() {
        Some(now) => format!(
            "now {now:.0} · avg {:.0} · min {:.0} / max {:.0} {unit}",
            mean(values),
            values.iter().copied().fold(f32::MAX, f32::min),
            values.iter().copied().fold(f32::MIN, f32::max)
        ),
        None => "no packets observed".into(),
    };
    let recent = app.live_within(3.0);
    let total: u32 = recent.iter().map(|s| s.packets).sum();
    let mix = |label: &'static str, count: u32, color: Color| {
        let share = count as f32 / total.max(1) as f32;
        let filled = (share * 8.0).round() as usize;
        Line::from(vec![
            format!("{label} ").into(),
            "█".repeat(filled).fg(color),
            "░".repeat(8 - filled.min(8)).dim(),
            format!(" {count} pkt ({:.0}%)", share * 100.0).dim(),
        ])
    };
    let lines = vec![
        Line::from("Wi-Fi Packet Rate".bold()),
        summary(&rates, "pkt/s").into(),
        sparkline(&rates, width).cyan().into(),
        Line::from("Wi-Fi RSSI".bold()),
        summary(&levels, "dBm").into(),
        sparkline(&levels, width).cyan().into(),
        Line::from("CSI Energy".bold()),
        sparkline(&energy, width).magenta().into(),
        Line::from(format!("BLE Adverts · {:.1}/s", app.adverts_per_second(5.0)).bold()),
        sparkline(&buckets, width).blue().into(),
        Line::from(format!("Packet mix (3s · {total} pkt)").bold()),
        mix(
            "MGMT",
            recent.iter().map(|s| s.management).sum(),
            Color::Cyan,
        ),
        mix("DATA", recent.iter().map(|s| s.data).sum(), Color::Green),
        mix(
            "CTRL",
            recent.iter().map(|s| s.control).sum(),
            Color::Yellow,
        ),
    ];
    frame.render_widget(
        Paragraph::new(lines).block(panel("Live Signal Sparklines & Packet Mix")),
        area,
    );
}

fn draw_columns<'a>(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    view: &View,
    is_active: bool,
    columns: &[(&'static str, u16, u8)],
    rows: Vec<(String, Vec<Line<'a>>)>,
) {
    let highest = columns
        .iter()
        .map(|(_, _, priority)| *priority)
        .max()
        .unwrap_or(0);
    let fits = |limit: &u8| {
        let shown = columns.iter().filter(|(_, _, priority)| priority <= limit);
        shown.map(|(_, width, _)| width + 1).sum::<u16>() + MIN_NAME_WIDTH + 3 <= area.width
    };
    let limit = (0..=highest).rev().find(fits).unwrap_or(0);
    let keep = |index: usize| columns[index].2 <= limit;
    let widths =
        columns.iter().enumerate().filter(|(i, _)| keep(*i)).map(
            |(_, (_, width, _))| match width {
                0 => Constraint::Fill(1),
                width => Constraint::Length(*width),
            },
        );
    let header = columns
        .iter()
        .enumerate()
        .filter(|(i, _)| keep(*i))
        .map(|(_, (name, _, _))| {
            if *name == view.key.title() {
                format!("{name} {}", if view.descending { "▼" } else { "▲" }).yellow()
            } else {
                (*name).into()
            }
        });
    let visible = area.height.saturating_sub(3) as usize;
    let count = rows.len();
    let (ids, rows): (Vec<String>, Vec<Vec<Line>>) = rows.into_iter().unzip();
    let selected = view.position(&ids);
    let offset = view.first_visible(selected, count, visible);
    let position = match count {
        0 => " nothing to show ".into(),
        _ => format!(
            " {}-{} of {count} ",
            offset + 1,
            (offset + visible).min(count)
        ),
    };
    let filter = view
        .filter
        .as_ref()
        .map(|kind| format!(" · only {kind}"))
        .unwrap_or_default();
    let border = if is_active {
        Style::new().yellow()
    } else {
        Style::new()
    };
    let block = panel(&format!("{title}{filter}"))
        .title_bottom(Line::from(position).right_aligned())
        .border_style(border);
    let rows = rows
        .into_iter()
        .enumerate()
        .skip(offset)
        .take(visible)
        .map(|(index, row)| {
            let style = if selected == Some(index) {
                Style::new().reversed()
            } else {
                Style::new()
            };
            Row::new(
                row.into_iter()
                    .enumerate()
                    .filter(|(i, _)| keep(*i))
                    .map(|(_, cell)| cell)
                    .collect::<Vec<_>>(),
            )
            .style(style)
        });
    let table = Table::new(rows, widths)
        .header(Row::new(header).bold())
        .block(block);
    frame.render_widget(table, area);
}

fn draw_wifi_table(frame: &mut Frame, area: Rect, app: &App) {
    let devices = app.wifi_devices();
    let routers = devices.iter().filter(|d| d.is_router).count();
    let title = format!(
        "Wi-Fi · {routers} routers, {} devices",
        devices.len() - routers
    );
    let columns = [
        ("Name", 0, 0),
        ("Type", 7, 0),
        ("Distance", 10, 0),
        ("Likely", 10, 0),
        ("RSSI", 4, 0),
        ("Trend", 8, 3),
        ("Ch", 2, 2),
        ("Sec", 6, 1),
        ("Seen", 6, 0),
    ];
    let rows = app.arranged_wifi().into_iter().map(|device| {
        let security = match device.security.as_str() {
            "OPEN" => Color::Red,
            "WEP" | "WPA" => Color::Yellow,
            "WPA3" | "WPA2/3" => Color::Green,
            "?" => Color::DarkGray,
            _ => Color::Cyan,
        };
        let cells = vec![
            Line::from(app.wifi_label(device)),
            Line::styled(
                device.kind(),
                if device.is_router {
                    Color::Cyan
                } else {
                    Color::LightGreen
                },
            ),
            Line::from(feet_and_inches(device.estimate.distance).bold()),
            Line::from(range(&device.estimate).dim()),
            Line::from(format!("{:.0}", device.rssi.steady.level)),
            Line::from(trend(&device.rssi)),
            Line::from(device.channel.to_string()),
            Line::styled(device.security.clone(), security),
            Line::from(format!("{:.0}s", app.now - device.rssi.last_seen)),
        ];
        (device.mac.clone(), cells)
    });
    draw_columns(
        frame,
        area,
        &title,
        &app.wifi_view,
        app.active == ActiveTable::Wifi,
        &columns,
        rows.collect(),
    );
}

fn draw_bluetooth_table(frame: &mut Frame, area: Rect, app: &App) {
    let devices = app.arranged_bluetooth();
    let state = if app.bluetooth_paused {
        " · paused"
    } else {
        ""
    };
    let title = format!("Bluetooth · {} devices{state}", app.devices().len());
    let columns = [
        ("Name", 0, 0),
        ("Type", 12, 0),
        ("MAC address", 17, 0),
        ("Zone", 9, 3),
        ("Distance", 10, 0),
        ("Likely", 10, 1),
        ("RSSI", 4, 2),
        ("Trend", 8, 4),
        ("Seen", 6, 0),
    ];
    let rows = devices.iter().map(|device| {
        let cells = vec![
            if device.name.is_empty() {
                "(no name)".dim().into()
            } else {
                Line::from(device.name.clone())
            },
            Line::from(device.kind()),
            Line::from(device.mac_address()),
            Line::styled(zone_name(device.zone()), zone_style(device.zone())),
            Line::from(feet_and_inches(device.estimate.distance).bold()),
            if device.is_calibrated {
                range(&device.estimate).green().into()
            } else {
                range(&device.estimate).dim().into()
            },
            Line::from(format!("{:.0}", device.rssi.unobstructed())),
            Line::from(trend(&device.rssi)),
            Line::from(format!("{:.0}s", app.now - device.rssi.last_seen)),
        ];
        (device.mac.clone(), cells)
    });
    draw_columns(
        frame,
        area,
        &title,
        &app.bluetooth_view,
        app.active == ActiveTable::Bluetooth,
        &columns,
        rows.collect(),
    );
}

fn draw_inspection(frame: &mut Frame, app: &App, inspection: &Inspection) {
    let full = frame.area();
    let width = full.width.min(92);
    let height = full.height.saturating_sub(4).min(44);
    let area = Rect::new(
        (full.width - width) / 2,
        (full.height - height) / 2,
        width,
        height,
    );
    let fact =
        |name: &str, value: String| Line::from(vec![format!("{name:<14}").dim(), value.into()]);
    let heading = |text: String| Line::from(text.yellow().bold());

    let (title, mut lines) = match inspection.table {
        ActiveTable::Bluetooth => match app.devices().into_iter().find(|d| d.mac == inspection.mac)
        {
            Some(device) => {
                let address = if !device.previous_macs.is_empty() {
                    format!("random, rotated {}×", device.previous_macs.len())
                } else if device.address_type % 2 == 0 {
                    "fixed".into()
                } else {
                    "random, may change".into()
                };
                let power = device
                    .tx_power
                    .map_or("not shared".into(), |power| format!("{power} dBm"));
                let mut facts = vec![
                    fact("Type", device.kind().into()),
                    fact(
                        "MAC address",
                        format!("{} ({address})", device.mac_address()),
                    ),
                    fact(
                        "Distance",
                        format!(
                            "{}, likely {}",
                            feet_and_inches(device.estimate.distance),
                            range(&device.estimate)
                        ),
                    ),
                    fact(
                        "Connections",
                        if device.accepts_connections {
                            "accepts them"
                        } else {
                            "only broadcasts"
                        }
                        .into(),
                    ),
                    fact(
                        "Signal",
                        format!(
                            "{:.0} dBm, transmit power {power}",
                            device.rssi.unobstructed()
                        ),
                    ),
                    fact(
                        "Last seen",
                        format!(
                            "{:.0}s ago, {} readings",
                            app.now - device.rssi.last_seen,
                            device.rssi.samples
                        ),
                    ),
                ];
                if let Some(tracker) = device.tracker {
                    let owner = match tracker.owner {
                        Owner::Near => "near its owner",
                        Owner::Away => "away from its owner",
                        Owner::Unknown => "doesn't say whether its owner is near",
                    };
                    facts.push(fact("Tracker", format!("{}, {owner}", tracker.kind)));
                }
                if let Some(category) = device.category {
                    facts.push(fact("Looks like", category.into()));
                }
                if !device.services.is_empty() {
                    let names: Vec<String> = device
                        .services
                        .iter()
                        .map(|id| services::describe(id))
                        .collect();
                    facts.push(fact("Offers", names.join(", ")));
                }
                if let Some(name) = &device.enrolled_as {
                    facts.insert(2, fact("Enrolled", format!("{name} (IRK matched)")));
                }
                (device.label(), facts)
            }
            None => (
                inspection.mac.clone(),
                vec![Line::from("No longer in range".dim())],
            ),
        },
        ActiveTable::Wifi => match app
            .wifi_devices()
            .into_iter()
            .find(|d| d.mac == inspection.mac)
        {
            Some(device) => {
                let maker = vendors::hardware(&device.mac);
                let is_private = vendors::is_private(&device.mac);
                let network = app
                    .wifi_devices()
                    .into_iter()
                    .find(|d| d.mac == device.network);
                let network_name = match network.and_then(|router| router.ssid.as_deref()) {
                    Some(ssid) if !ssid.is_empty() => ssid.into(),
                    Some(_) => format!("hidden ({})", device.network),
                    None => format!("name unknown ({})", device.network),
                };
                let security = network.map_or("?", |router| router.security.as_str());
                let (frames, sent, received) = device.traffic.per_second(app.now, 10.0);
                let mut facts = vec![
                    fact("Type", device.kind().into()),
                    fact(
                        "Maker",
                        maker
                            .unwrap_or(if is_private {
                                "hidden by a private address"
                            } else {
                                "unknown"
                            })
                            .into(),
                    ),
                ];
                if let Some(product) = maker
                    .and_then(vendors::likely_product)
                    .filter(|_| !device.is_router)
                {
                    facts.push(fact("Probably", product.into()));
                }
                facts.extend([
                    fact(
                        "MAC address",
                        format!(
                            "{} ({})",
                            device.mac,
                            if is_private { "random" } else { "fixed" }
                        ),
                    ),
                    fact(
                        "Network",
                        format!("{network_name}, channel {}, {security}", device.channel),
                    ),
                    fact(
                        "Distance",
                        format!(
                            "{}, likely {}",
                            feet_and_inches(device.estimate.distance),
                            range(&device.estimate)
                        ),
                    ),
                    fact("Signal", format!("{:.0} dBm", device.rssi.steady.level)),
                    fact(
                        "Wi-Fi type",
                        if device.traffic.is_80211n {
                            "802.11n (Wi-Fi 4) or newer"
                        } else {
                            "only basic 802.11b/g heard so far"
                        }
                        .into(),
                    ),
                    fact(
                        "Heard",
                        format!(
                            "{:.0}s ago, first {:.0}s ago",
                            app.now - device.rssi.last_seen,
                            app.now - device.first_seen
                        ),
                    ),
                ]);
                if device.is_router {
                    let clients = app
                        .wifi_devices()
                        .iter()
                        .filter(|d| !d.is_router && d.network == device.mac)
                        .count();
                    facts.push(fact("Devices on it", format!("{clients} heard")));
                } else {
                    let history = device.traffic.history(app.now, 50);
                    facts.extend([
                        fact(
                            "Power",
                            if device.traffic.sleeps {
                                "sleeps between messages"
                            } else {
                                "stays awake"
                            }
                            .into(),
                        ),
                        fact(
                            "Activity",
                            format!(
                                "{frames:.1} packets/s, sending {}/s, receiving {}/s",
                                data_size(sent),
                                data_size(received)
                            ),
                        ),
                        fact(
                            "Total heard",
                            format!(
                                "sent {}, received {}",
                                data_size(device.traffic.sent as f64),
                                data_size(device.traffic.received as f64)
                            ),
                        ),
                        Line::from(vec![
                            format!("{:<14}", format!("Last {TRAFFIC_HISTORY:.0}s")).dim(),
                            sparkline(&history, 50).cyan(),
                        ]),
                    ]);
                }
                facts.push(fact(
                    "IP address",
                    inspection.address.clone().unwrap_or("not found yet".into()),
                ));
                (app.wifi_label(device), facts)
            }
            None => (
                inspection.mac.clone(),
                vec![Line::from("No longer in range".dim())],
            ),
        },
    };

    lines.push(Line::default());
    let status = Line::from(inspection.status.clone());
    lines.push(if inspection.is_running {
        status.cyan()
    } else {
        status.green()
    });
    if let Some(password) = &app.password {
        lines.push(Line::from(
            format!("Password: {}_", "•".repeat(password.chars().count())).yellow(),
        ));
    }
    if let Some(name) = &app.network_name {
        lines.push(Line::from(format!("Network name: {name}_").yellow()));
    }
    if !inspection.details.is_empty() {
        lines.extend([Line::default(), heading("What it says about itself".into())]);
        lines.extend(inspection.details.iter().map(|(name, value)| {
            let value = if name == "Announces" {
                services::announced_name(value)
            } else {
                value
            };
            fact(name, value.into())
        }));
    }
    if !inspection.values.is_empty() {
        lines.extend([Line::default(), heading("Device details".into())]);
        lines.extend(inspection.values.iter().map(|(uuid, bytes)| {
            fact(
                services::bluetooth_name(uuid).unwrap_or(uuid),
                services::decode(uuid, bytes),
            )
        }));
    }
    if !inspection.services.is_empty() {
        lines.extend([
            Line::default(),
            heading(format!("{} services", inspection.services.len())),
        ]);
    }
    for service in &inspection.services {
        lines.push(services::describe(&service.uuid).bold().into());
        lines.extend(service.characteristics.iter().map(|(uuid, bits)| {
            Line::from(vec![
                format!("  {}", services::describe(uuid)).into(),
                format!("  {}", services::permissions(*bits)).dim(),
            ])
        }));
    }
    if inspection.address.is_some() {
        lines.extend([
            Line::default(),
            heading(format!("{} open services", inspection.ports.len())),
        ]);
        lines.extend(
            inspection
                .ports
                .iter()
                .map(|port| fact(&format!("Port {port}"), services::port_name(*port).into())),
        );
        if inspection.ports.is_empty() && !inspection.is_running {
            lines.push("None of the common ones are open".dim().into());
        }
    }

    let keys = match (
        app.password.as_ref().or(app.network_name.as_ref()),
        &inspection.joinable,
    ) {
        (Some(_), _) => " Enter continue · Esc cancel ",
        (None, Some(_)) => " j join network · Esc close ",
        (None, None) => " ↑↓ scroll · Enter run again · Esc close ",
    };
    let block = panel(&title)
        .border_style(Style::new().yellow())
        .title_bottom(Line::from(keys).centered());
    let bottom = (lines.len() as u16).saturating_sub(height.saturating_sub(2));
    inspection.scroll.set(inspection.scroll.get().min(bottom));
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((inspection.scroll.get(), 0))
            .block(block),
        area,
    );
}

fn clock(seconds: f64) -> String {
    format!("{}:{:02}", seconds as u64 / 60, seconds as u64 % 60)
}

fn tags(app: &App) -> Vec<Span<'static>> {
    let mut tags = Vec::new();
    let label = app.label.as_deref().unwrap_or("no label");
    if let Some(recorder) = &app.recorder {
        let time = clock(app.now - recorder.started);
        let size = data_size(recorder.bytes as f64);
        let text = format!(" REC {time} · {label} · {size} · l label · r stop ");
        tags.push(text.white().on_red().bold());
    }
    if let Some(replay) = &app.replay {
        let time = clock(app.now.min(replay.length));
        let state = if app.now > replay.length {
            "finished"
        } else {
            label
        };
        let missing = if replay.is_cut_short {
            " · end missing"
        } else {
            ""
        };
        let text = format!(
            " REPLAY {time} of {} · {state}{missing} ",
            clock(replay.length)
        );
        tags.push(text.black().on_cyan().bold());
    }
    if app.bluetooth_paused {
        let text = if app.replay.is_some() {
            " Bluetooth paused "
        } else {
            " WI-FI FOCUS · Bluetooth paused · b resume "
        };
        tags.push(text.black().on_yellow().bold());
    }
    tags
}

fn notice<'a>(app: &'a App, usual: Vec<Span<'a>>) -> Line<'a> {
    let tags = tags(app);
    let alerts = app.tracker_alerts();
    let Some(nearest) = alerts.first() else {
        if tags.is_empty() {
            return usual.into();
        }
        let notice = ["  ".into(), app.notice.as_str().cyan()];
        return tags.into_iter().chain(notice).collect();
    };
    let owner = match nearest.tracker.map(|tracker| tracker.owner) {
        Some(Owner::Away) => "owner not around",
        _ => "owner unknown",
    };
    let more = match alerts.len() - 1 {
        0 => String::new(),
        count => format!(" (+{count} more)"),
    };
    let minutes = (app.now - nearest.alone_since.unwrap_or(app.now)) / 60.0;
    let alert = Line::from(
        format!(
            " TRACKER NEARBY: {} about {} away for {minutes:.0} min, {owner}{more} · t dismiss ",
            nearest.kind(),
            feet_and_inches(nearest.estimate.distance),
        )
        .white()
        .on_red()
        .bold(),
    );
    alert.into_iter().chain(tags).collect()
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App, show_radar: bool, show_side: bool) {
    let hint = match (show_radar, show_side) {
        (true, true) => "",
        (false, true) => " · make the window taller to see all distances",
        (true, false) => " · make the window wider to see board health",
        (false, false) => " · make the window bigger to see distances and board health",
    };
    let keys = "Tab list · 1-4 sort · f filter · ↑↓ select · Enter inspect · s scan · c calibrate · [ ] sensitivity · +/- rate · q quit";
    let lines = vec![
        notice(
            app,
            vec![
                "v signals · b Wi-Fi focus · r record · ".dim(),
                app.notice.as_str().cyan(),
                hint.dim(),
            ],
        ),
        Line::from(keys.dim()),
    ];
    frame.render_widget(Paragraph::new(lines).centered(), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    use std::time::Duration;

    #[test]
    fn distances_use_feet_and_inches() {
        assert_eq!(feet_and_inches(1.0), "3'3\"");
        assert_eq!(feet_and_inches(0.3047), "1'0\"");
        assert_eq!(feet_and_inches(100.0), "200'+");
        let estimate = |nearest, distance, farthest| Estimate {
            distance,
            nearest,
            farthest,
        };
        assert_eq!(range(&estimate(0.5, 1.0, 2.0)), "1'8\"-6'7\"");
        assert_eq!(range(&estimate(11.0, 17.0, 25.0)), "36'-82'");
    }

    #[test]
    fn dashboard_renders_at_common_sizes() {
        let mut app = App::new(
            crate::source::mock(),
            Some(("Mock Network".into(), String::new())),
            "unused".into(),
            None,
        );
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            app.update();
        }
        for (width, height) in [(190, 56), (150, 56), (120, 40), (80, 24), (20, 5)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw(frame, &app)).unwrap();
            let screen = terminal.backend().to_string();
            println!("{screen}");
            if width >= 120 {
                for text in [
                    "Presence & motion",
                    "64 Subcarriers",
                    "Phone",
                    "MAC address",
                    "AA:BB:CC:11:22:33",
                    "Mock Network",
                    "q quit",
                ] {
                    assert!(screen.contains(text), "{width}x{height} is missing {text}");
                }
            }
            assert_eq!(screen.contains("Wi-Fi Distance"), height >= FULL_HEIGHT);
            assert_eq!(screen.contains("Distance from ESP32"), width == 190);
            assert_eq!(screen.contains("ESP32 Health"), width == 190);
        }
        app.select(1);
        let mut terminal = Terminal::new(TestBackend::new(190, 56)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let screen = terminal.backend().to_string();
        println!("{screen}");
        assert!(screen.contains('◉'));
    }

    #[test]
    fn signals_page_shows_the_waterfall_and_health() {
        let mut app = App::new(crate::source::mock(), None, "unused".into(), None);
        app.show_signals = true;
        let render = |app: &App, width, height| {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw(frame, app)).unwrap();
            terminal.backend().to_string()
        };
        assert!(render(&app, 190, 56).contains("No health reports yet"));
        for _ in 0..35 {
            std::thread::sleep(Duration::from_millis(100));
            app.update();
        }
        for (width, height) in [(190, 56), (130, 40), (80, 24), (20, 5)] {
            let screen = render(&app, width, height);
            println!("{screen}");
            if width >= 130 {
                for text in [
                    "CSI Waterfall",
                    "▀▀▀",
                    "°F",
                    "power on",
                    "CSI queue",
                    "/32 · lost 0 (0 in 60s)",
                ] {
                    assert!(screen.contains(text), "{width}x{height} is missing {text}");
                }
            }
        }
        assert!(render(&app, 120, 40).contains("Unreadable lines"));
        let small = render(&app, 80, 24);
        assert!(small.contains("Wi-Fi queue") && small.contains("window taller"));
        app.has_temperature = false;
        assert!(render(&app, 190, 56).contains("no working sensor"));
    }

    #[test]
    fn waterfall_colors_follow_the_size_of_the_change() {
        assert_eq!(change_color(0, Some(1.0)), Color::Reset);
        assert_eq!(change_color(5, None), Color::Reset);
        assert_eq!(change_color(5, Some(f32::NAN)), Color::Reset);
        assert_eq!(change_color(5, Some(0.01)), change_color(5, Some(-0.01)));
        assert_eq!(change_color(5, Some(9.0)), Color::Indexed(STRONGER[5]));
        assert_eq!(change_color(5, Some(-9.0)), Color::Indexed(WEAKER[5]));
    }

    #[test]
    fn distance_list_scrolls_to_the_selected_device() {
        let estimate = Estimate {
            distance: 2.0,
            nearest: 1.0,
            farthest: 4.0,
        };
        let render = |selected: Option<usize>, height| {
            let devices: Vec<Ranged> = (0..20)
                .map(|i| Ranged {
                    mac: "",
                    label: format!("Item{i:02}"),
                    estimate: &estimate,
                    style: Style::new(),
                    is_selected: selected == Some(i),
                })
                .collect();
            let mut terminal = Terminal::new(TestBackend::new(34, height)).unwrap();
            terminal
                .draw(|frame| draw_ranges(frame, frame.area(), "Test", &devices))
                .unwrap();
            terminal.backend().to_string()
        };
        assert!(render(None, 10).contains("Item00"));
        for index in 0..20 {
            let screen = render(Some(index), 10);
            assert!(screen.contains(&format!("Item{index:02}")) && screen.contains('◉'));
            assert!(screen.contains(&format!("{} of 20", index + 1)));
        }
        render(Some(19), 2);
    }

    #[test]
    fn range_scale_is_logarithmic_and_bounded() {
        let at = |feet: f32| range_position(feet * METERS_PER_FOOT, 101);
        assert_eq!((at(0.1), at(1.0), at(200.0), at(900.0)), (0, 0, 100, 100));
        assert!((at(10.0) * 2).abs_diff(at(100.0)) <= 1);
    }

    #[test]
    fn wifi_inspection_explains_a_ring_device() {
        let mut app = App::new(
            crate::source::mock(),
            Some(("Mock Network".into(), String::new())),
            "unused".into(),
            None,
        );
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(50));
            app.update();
        }
        app.wifi_view.selected = Some("649a63000004".into());
        app.inspect();
        app.inspection
            .as_mut()
            .unwrap()
            .details
            .push(("Announces".into(), "_hap._tcp.local".into()));
        let mut terminal = Terminal::new(TestBackend::new(150, 56)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let screen = terminal.backend().to_string();
        println!("{screen}");
        for text in [
            "Video doorbell",
            "Mock Network, channel 11",
            "sleeps between",
            "sending",
            "Apple HomeKit",
        ] {
            assert!(screen.contains(text), "missing {text}");
        }
    }

    #[test]
    fn ble_inspection_shows_enrollment_and_rotation() {
        let (line_tx, lines) = std::sync::mpsc::channel();
        let (commands, _command_rx) = std::sync::mpsc::channel();
        let source = crate::source::Source {
            name: "test".into(),
            lines,
            commands,
        };
        let mut app = App::new(source, None, "unused".into(), None);
        let irk = [0x45; 16];
        app.enroll(crate::irk::EnrolledDevice {
            name: "Personal sensor".into(),
            irk,
        });
        for nonce in [1, 2] {
            let mac = crate::irk::generate_rpa(&irk, [0, 0, nonce]);
            line_tx
                .send(format!("BLE,1,{mac},-55,127,1,0,,Sensor").into())
                .unwrap();
        }
        app.update();
        app.switch_table();
        app.inspect();
        let mut terminal = Terminal::new(TestBackend::new(150, 56)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let screen = terminal.backend().to_string();
        assert!(screen.contains("Personal sensor (IRK matched)"));
        assert!(screen.contains("random, rotated 1×"));
    }

    #[test]
    fn inspection_panel_shows_services() {
        let mut app = App::new(crate::source::mock(), None, "unused".into(), None);
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(50));
            app.update();
        }
        app.switch_table();
        app.inspect();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(50));
            app.update();
        }
        assert_eq!(app.inspection.as_ref().unwrap().status, "Finished");
        let inspection = app.inspection.as_mut().unwrap();
        inspection.values.push(("2a19".into(), vec![87]));
        inspection.services.push(crate::app::Service {
            uuid: "180f".into(),
            characteristics: vec![("2a19".into(), 0x12)],
        });
        for (width, height) in [(150, 56), (60, 20), (10, 3)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw(frame, &app)).unwrap();
            let screen = terminal.backend().to_string();
            if width == 150 {
                for text in [
                    "Phone · Apple",
                    "Battery (180f)",
                    "read, notify",
                    "87%",
                    "Esc close",
                ] {
                    assert!(screen.contains(text), "missing {text}");
                }
            }
        }
    }
}
