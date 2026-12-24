use ratatui::{prelude::*, widgets::*};
use std::collections::HashMap;

use crate::app::{
    ActiveTable, App, Inspection, Status, Zone, DEVICE_TIMEOUT, METERS_PER_FOOT, MOTION_THRESHOLD,
    PRESENCE_HOLD, ROOM_FEET, SMALL_THRESHOLD, TRAFFIC_HISTORY,
};
use crate::protocol::{active_subcarriers, is_guard, SUBCARRIERS};
use crate::services;
use crate::signal::{mean, median, Estimate, Rssi};
use crate::vendors;
use crate::view::View;

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const BLUETOOTH_RADAR_FEET: f32 = 50.0;
const WIFI_RADAR_FEET: f32 = 100.0;
const MAX_FEET: f32 = 200.0;
const MIN_NAME_WIDTH: u16 = 12;
const FULL_HEIGHT: u16 = 51;

pub fn draw(frame: &mut Frame, app: &App) {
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
    if show_radar {
        let [wifi_radar, activity, bluetooth_radar] = Layout::horizontal([Constraint::Fill(1); 3])
            .spacing(1)
            .areas(radar_row);
        let wifi = app.wifi_devices().into_iter().map(|d| {
            let style = if d.is_router {
                Style::new().cyan()
            } else {
                Style::new().light_green()
            };
            (app.wifi_label(d), d.estimate.distance, style)
        });
        let bluetooth = app
            .devices()
            .into_iter()
            .map(|d| (d.label(), d.estimate.distance, zone_style(d.zone())));
        draw_radar(
            frame,
            wifi_radar,
            "Wi-Fi Radar",
            WIFI_RADAR_FEET,
            wifi.collect(),
        );
        draw_activity(frame, activity, app);
        draw_radar(
            frame,
            bluetooth_radar,
            "Bluetooth Radar",
            BLUETOOTH_RADAR_FEET,
            bluetooth.collect(),
        );
    }
    draw_wifi_table(frame, wifi_table, app);
    draw_bluetooth_table(frame, bluetooth_table, app);
    draw_footer(frame, footer, app, show_radar);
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
            "CSI fps",
            Line::from(format!(
                "{:.0} of {} requested",
                app.csi_per_second(),
                app.rate_hz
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
    draw_pairs(frame, area, "Bluetooth (BLE) Stats", pairs);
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

fn draw_radar(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    reach: f32,
    devices: Vec<(String, f32, Style)>,
) {
    let inner = area.width.saturating_sub(4) as usize;
    let label_width = (inner * 2 / 5).max(8);
    let width = inner.saturating_sub(label_width + 9).max(8);
    let position = |distance: f32| {
        ((distance / METERS_PER_FOOT / reach * (width - 1) as f32).round() as usize).min(width - 1)
    };
    let mut scale = vec![' '; width];
    for tick in [0.0, reach / 2.0, reach] {
        let label = format!("{tick:.0}'");
        let start = position(tick * METERS_PER_FOOT).min(width - label.len());
        scale.splice(start..start + label.len(), label.chars());
    }
    let scale: String = scale.into_iter().collect();
    let mut lines = vec![Line::from(vec![
        format!("{:<label_width$} ", "[ESP32]").cyan().bold(),
        scale.dim(),
    ])];
    lines.extend(devices.iter().map(|(label, distance, style)| {
        let at = position(*distance);
        let label: String = label.chars().take(label_width).collect();
        Line::from(vec![
            format!("{label:<label_width$} ").into(),
            "─".repeat(at).dim(),
            Span::styled("●", *style),
            "─".repeat(width - 1 - at).dim(),
            format!(" {:>7}", feet_and_inches(*distance)).into(),
        ])
    }));
    if devices.is_empty() {
        lines.push("nothing in range yet".dim().into());
    }
    frame.render_widget(
        Paragraph::new(lines).block(panel(&format!("{title} · 0 → {reach:.0} feet"))),
        area,
    );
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
    let title = format!("Bluetooth · {} devices", app.devices().len());
    let columns = [
        ("Name", 0, 0),
        ("Type", 9, 0),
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

fn draw_footer(frame: &mut Frame, area: Rect, app: &App, show_radar: bool) {
    let hint = if show_radar {
        ""
    } else {
        " · make the window taller to see the radar"
    };
    let keys = "Tab list · 1-4 sort · f filter · ↑↓ select · Enter inspect · s scan · c calibrate · [ ] sensitivity · +/- rate · q quit";
    let lines = vec![
        Line::from(vec![app.notice.as_str().cyan(), hint.dim()]),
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
            assert_eq!(screen.contains("Wi-Fi Radar"), height >= FULL_HEIGHT);
        }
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
                .send(format!("BLE,1,{mac},-55,127,1,0,,Sensor"))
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
