mod app;
mod broadcast;
mod frame;
mod irk;
mod protocol;
mod recording;
mod services;
mod signal;
mod source;
mod ui;
mod vendors;
mod view;

use clap::Parser;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};
use ratatui::DefaultTerminal;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use app::{App, DEFAULT_SENSITIVITY, METERS_PER_FOOT};
use recording::Replay;
use view::SortKey;

#[derive(Parser)]
#[command(about, version)]
struct Args {
    #[arg(
        long,
        default_value = "/dev/ttyUSB0",
        help = "Serial port of the ESP32"
    )]
    port: String,
    #[arg(
        long,
        help = "2.4 GHz network to join for CSI; omit to listen passively"
    )]
    ssid: Option<String>,
    #[arg(long, requires = "ssid", help = "Join a network that has no password")]
    open: bool,
    #[arg(
        long,
        default_value = "data",
        help = "Folder for saved calibration and BLE enrollments"
    )]
    data_dir: PathBuf,
    #[arg(long, value_parser = feet, requires = "ssid", help = "Real distance to your router, such as 20 or 19ft8in")]
    router_distance: Option<f32>,
    #[arg(long, default_value_t = DEFAULT_SENSITIVITY, value_parser = clap::value_parser!(u8).range(1..=10), help = "Motion sensitivity from 1 to 10")]
    sensitivity: u8,
    #[arg(long, help = "Use simulated data instead of an ESP32")]
    mock: bool,
    #[arg(long, value_name = "FILE", conflicts_with_all = ["mock", "ssid"], help = "Play back a recording made with the r key")]
    replay: Option<PathBuf>,
    #[arg(long, requires = "replay", conflicts_with_all = ["report", "mock", "ssid"], default_value_t = 1.0, value_parser = speed, help = "Playback speed from 0.1 to 20")]
    speed: f64,
    #[arg(
        long,
        requires = "replay",
        conflicts_with_all = ["mock", "ssid"],
        help = "Print how well motion detection matched each label, then exit"
    )]
    report: bool,
}

fn speed(text: &str) -> Result<f64, String> {
    text.parse()
        .ok()
        .filter(|speed| (0.1..=20.0).contains(speed))
        .ok_or_else(|| "use a number from 0.1 to 20".into())
}

fn feet(text: &str) -> Result<f32, String> {
    let plain = text
        .replace("ft", "'")
        .replace("in", "")
        .replace(['"', ' '], "");
    let (feet, inches) = plain.split_once('\'').unwrap_or((&plain, ""));
    let inches = if inches.is_empty() { "0" } else { inches };
    match (feet.parse::<f32>(), inches.parse::<f32>()) {
        (Ok(feet), Ok(inches))
            if feet.is_finite()
                && feet >= 0.0
                && (0.0..12.0).contains(&inches)
                && feet + inches > 0.0 =>
        {
            Ok(feet + inches / 12.0)
        }
        _ => Err("use feet, or feet and inches, such as 20 or 19ft8in".into()),
    }
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    let wifi = match args.ssid {
        Some(ssid) if args.open => Some((ssid, String::new())),
        Some(ssid) => {
            let password = match std::env::var("WIFI_PASSWORD") {
                Ok(password) => password,
                Err(_) => rpassword::prompt_password(format!("Password for {ssid}: "))?,
            };
            Some((ssid, password))
        }
        None => None,
    };
    let recording = args.replay.as_deref().map(recording::load).transpose()?;
    let source = if recording.is_some() {
        source::silent("the recording")
    } else if args.mock {
        source::mock()
    } else {
        source::serial(&args.port)?
    };
    let router_distance = args.router_distance.map(|feet| feet * METERS_PER_FOOT);
    let mut app = App::new(source, wifi, args.data_dir, router_distance);
    if args.mock {
        app.enroll(irk::EnrolledDevice {
            name: "Mock enrolled phone".into(),
            irk: source::MOCK_IRK,
        });
    }
    app.sensitivity = args.sensitivity;
    if let Some(recording) = recording {
        let mut replay = Replay::new(recording.packets, args.speed);
        replay.is_cut_short = recording.is_cut_short;
        if args.report {
            let rows = recording::measure(&mut app, replay);
            print!("{}", recording::report(&rows, args.sensitivity));
            if recording.is_cut_short {
                println!("The end of this recording is missing.");
            }
            return Ok(());
        }
        app.replay = Some(replay);
    }

    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut app);
    ratatui::restore();
    result
}

fn run(terminal: &mut DefaultTerminal, app: &mut App) -> io::Result<()> {
    loop {
        app.update();
        terminal.draw(|frame| ui::draw(frame, app))?;
        if !event::poll(Duration::from_millis(80))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(());
        }
        if app.password.is_some() || app.network_name.is_some() {
            on_typing_key(app, key.code);
        } else if app.inspection.is_some() {
            on_inspection_key(app, key.code);
        } else if key.code == KeyCode::Char('q') {
            return Ok(());
        } else {
            on_key(app, key.code);
        }
    }
}

fn on_typing_key(app: &mut App, key: KeyCode) {
    let is_name = app.network_name.is_some();
    let Some(text) = app.network_name.as_mut().or(app.password.as_mut()) else {
        return;
    };
    match key {
        KeyCode::Enter if is_name => app.finish_network_name(),
        KeyCode::Enter => app.finish_join(),
        KeyCode::Esc => (app.network_name, app.password) = (None, None),
        KeyCode::Backspace => {
            text.pop();
        }
        KeyCode::Char(character) => text.push(character),
        _ => {}
    }
}

fn on_inspection_key(app: &mut App, key: KeyCode) {
    let Some(inspection) = &mut app.inspection else {
        return;
    };
    match key {
        KeyCode::Esc | KeyCode::Char('q') => app.inspection = None,
        KeyCode::Enter if !inspection.is_running => app.inspect(),
        KeyCode::Char('j') => app.start_join(),
        KeyCode::Down => inspection
            .scroll
            .set(inspection.scroll.get().saturating_add(1)),
        KeyCode::Up => inspection
            .scroll
            .set(inspection.scroll.get().saturating_sub(1)),
        _ => {}
    }
}

fn on_key(app: &mut App, key: KeyCode) {
    match key {
        KeyCode::Char('v') => app.show_signals = !app.show_signals,
        KeyCode::Char('s') => app.scan(),
        KeyCode::Char('t') => app.dismiss_trackers(),
        KeyCode::Char('b') => app.toggle_focus(),
        KeyCode::Char('r') => app.toggle_recording(),
        KeyCode::Char('l') => app.next_label(),
        KeyCode::Char(']') => app.change_sensitivity(1),
        KeyCode::Char('[') => app.change_sensitivity(-1),
        KeyCode::Char('+' | '=') => app.change_rate(20),
        KeyCode::Char('-') => app.change_rate(-20),
        KeyCode::Esc => app.show_signals = false,
        _ if app.show_signals => {}
        KeyCode::Enter => app.inspect(),
        KeyCode::Tab => app.switch_table(),
        KeyCode::Char('1') => app.active_view().sort_by(SortKey::Name),
        KeyCode::Char('2') => app.active_view().sort_by(SortKey::Type),
        KeyCode::Char('3') => app.active_view().sort_by(SortKey::Distance),
        KeyCode::Char('4') => app.active_view().sort_by(SortKey::Seen),
        KeyCode::Char('f') => app.next_filter(),
        KeyCode::Down => app.select(1),
        KeyCode::Up => app.select(-1),
        KeyCode::Right => app.cycle_distance(1),
        KeyCode::Left => app.cycle_distance(-1),
        KeyCode::Char('c') => app.calibrate_selected(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{feet, Args};
    use clap::Parser;

    #[test]
    fn replay_options_need_a_replay() {
        let accepts = |line: &str| Args::try_parse_from(line.split(' ')).is_ok();
        for mode in ["--mock", "--ssid Home", "--port x"] {
            assert!(accepts(&format!("app {mode}")));
            for option in ["--report", "--speed 2"] {
                assert!(!accepts(&format!("app {mode} {option}")), "{mode} {option}");
            }
        }
        assert!(accepts("app --replay x --report"));
        assert!(accepts("app --replay x --speed 2"));
    }

    #[test]
    fn reads_feet_and_inches() {
        for text in ["19.5", "19ft6in", "19'6\"", "19' 6"] {
            assert_eq!(feet(text), Ok(19.5), "{text}");
        }
        for text in ["", "0", "-5", "5ft13in", "NaN", "6m"] {
            assert!(feet(text).is_err(), "{text}");
        }
    }
}
