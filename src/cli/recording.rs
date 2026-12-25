use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::app::{App, Status, MOTION_THRESHOLD, SMALL_THRESHOLD};
use crate::frame::Packet;
use crate::signal::median;

const HEADER: &[u8] = b"ESPRESENSE RECORDING 1\n";
const FOLDER: &str = "recordings";
pub const LABELS: [&str; 3] = ["empty", "still", "moving"];
const STEP: f64 = 0.08;
const TRIM_SECONDS: f64 = 10.0;

pub struct Recorder {
    file: BufWriter<File>,
    pub path: PathBuf,
    pub started: f64,
    pub bytes: u64,
    flushed: f64,
}

impl Recorder {
    pub fn create(data_dir: &Path, now: f64) -> io::Result<Self> {
        let folder = data_dir.join(FOLDER);
        std::fs::create_dir_all(&folder)?;
        let mut number = 1;
        let (path, file) = loop {
            let path = folder.join(format!("recording-{number}.esprec"));
            let mut options = OpenOptions::new();
            match options.write(true).create_new(true).mode(0o600).open(&path) {
                Ok(file) => break (path, file),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
                Err(error) => return Err(error),
            }
        };
        let mut recorder = Self {
            file: BufWriter::new(file),
            path,
            started: now,
            bytes: 0,
            flushed: now,
        };
        recorder.file.write_all(HEADER)?;
        Ok(recorder)
    }

    pub fn write(&mut self, now: f64, packet: &Packet) -> io::Result<()> {
        let (kind, body) = match packet {
            Packet::Text(line) => (0, line.as_bytes()),
            Packet::Frame(body) => (1, body.as_slice()),
            Packet::Label(label) => (2, label.as_bytes()),
        };
        let Ok(length) = u16::try_from(body.len()) else {
            return Ok(());
        };
        let ms = ((now - self.started) * 1000.0) as u32;
        self.file.write_all(&ms.to_le_bytes())?;
        self.file.write_all(&[kind])?;
        self.file.write_all(&length.to_le_bytes())?;
        self.file.write_all(body)?;
        self.bytes += 7 + body.len() as u64;
        if now - self.flushed >= 1.0 {
            self.flushed = now;
            self.file.flush()?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<PathBuf> {
        self.file.flush()?;
        Ok(self.path)
    }
}

pub type Recording = Vec<(f64, Packet)>;

pub fn load(path: &Path) -> io::Result<Recording> {
    let mut file = BufReader::new(File::open(path)?);
    let invalid = |reason: &str| io::Error::new(ErrorKind::InvalidData, reason);
    let mut header = [0; HEADER.len()];
    if file.read_exact(&mut header).is_err() || header != HEADER {
        return Err(invalid("this isn't an espresense recording"));
    }
    let mut recording = Vec::new();
    let mut head = [0; 7];
    while file.read_exact(&mut head).is_ok() {
        let [a, b, c, d, kind, low, high] = head;
        let mut body = vec![0; u16::from_le_bytes([low, high]) as usize];
        if file.read_exact(&mut body).is_err() {
            break;
        }
        let text = |body| String::from_utf8(body).map_err(|_| invalid("the recording is damaged"));
        let packet = match kind {
            0 => Packet::Text(text(body)?),
            1 => Packet::Frame(body),
            2 => Packet::Label(text(body)?),
            _ => return Err(invalid("the recording is damaged")),
        };
        recording.push((u32::from_le_bytes([a, b, c, d]) as f64 / 1000.0, packet));
    }
    if recording.is_empty() {
        return Err(invalid("the recording is empty"));
    }
    Ok(recording)
}

pub fn length(recording: &Recording) -> f64 {
    recording.last().map_or(0.0, |(time, _)| *time)
}

struct Sample {
    time: f64,
    score: f32,
    csi: f32,
}

pub struct Row {
    pub label: String,
    pub seconds: f64,
    pub moving: f32,
    pub small: f32,
    pub still: f32,
    pub score: f32,
    pub csi: f32,
}

pub fn measure(app: &mut App, recording: Recording) -> Vec<Row> {
    let end = length(&recording);
    let mut packets = recording.into_iter().peekable();
    let mut segments: Vec<(String, f64, Vec<Sample>)> = vec![("no label".into(), 0.0, Vec::new())];
    let mut now = 0.0;
    while now <= end + STEP {
        let mut batch = Vec::new();
        while let Some((time, packet)) = packets.next_if(|(time, _)| *time <= now) {
            if let Packet::Label(label) = &packet {
                segments.push((label.clone(), time, Vec::new()));
            }
            batch.push(packet);
        }
        app.step(now, batch);
        if app.presence.status != Status::Waiting {
            segments.last_mut().unwrap().2.push(Sample {
                time: now,
                score: app.presence.fused as f32,
                csi: app.csi_per_second() as f32,
            });
        }
        now += STEP;
    }
    let ends: Vec<f64> = segments
        .iter()
        .skip(1)
        .map(|(_, start, _)| *start)
        .chain([end])
        .collect();
    let mut kept: Vec<(String, Vec<Sample>)> = Vec::new();
    for ((label, start, samples), end) in segments.into_iter().zip(ends) {
        let samples = samples
            .into_iter()
            .filter(|s| s.time >= start + TRIM_SECONDS && s.time <= end - TRIM_SECONDS);
        match kept.iter_mut().find(|(known, _)| *known == label) {
            Some((_, all)) => all.extend(samples),
            None => kept.push((label, samples.collect())),
        }
    }
    kept.into_iter()
        .filter(|(_, samples)| !samples.is_empty())
        .map(|(label, samples)| {
            let count = samples.len() as f32;
            let percent = |from: u8, to: u8| {
                let inside = |s: &&Sample| (from as f32..to as f32).contains(&s.score);
                100.0 * samples.iter().filter(inside).count() as f32 / count
            };
            Row {
                label,
                seconds: samples.len() as f64 * STEP,
                moving: percent(MOTION_THRESHOLD, u8::MAX),
                small: percent(SMALL_THRESHOLD, MOTION_THRESHOLD),
                still: percent(0, SMALL_THRESHOLD),
                score: median(&samples.iter().map(|s| s.score).collect::<Vec<_>>()),
                csi: samples.iter().map(|s| s.csi).sum::<f32>() / count,
            }
        })
        .collect()
}

pub fn report(rows: &[Row]) -> String {
    let mut text =
        String::from("Label      Seconds   Moving    Small    Still   Score   Wi-Fi/s\n");
    for row in rows {
        text += &format!(
            "{:<10} {:>7.0} {:>7.0}% {:>7.0}% {:>7.0}% {:>7.0} {:>9.0}\n",
            row.label, row.seconds, row.moving, row.small, row.still, row.score, row.csi
        );
    }
    if rows.is_empty() {
        text += "Nothing to measure. Each label needs more than 20 seconds of data.\n";
    }
    text + "\nMoving, Small and Still are what the app reported. The first and last 10 seconds of each label are left out.\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::recorded;

    fn folder(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("espresense-{name}-{}", std::process::id()))
    }

    #[test]
    fn recordings_survive_a_round_trip_and_a_cut_off_end() {
        let folder = folder("round-trip");
        let packets = [
            (10.0, Packet::from("BOOT")),
            (10.5, Packet::Frame(vec![1, 0, 10, 255])),
            (12.0, Packet::Label("still".into())),
        ];
        let mut recorder = Recorder::create(&folder, 10.0).unwrap();
        for (now, packet) in &packets {
            recorder.write(*now, packet).unwrap();
        }
        let path = recorder.finish().unwrap();
        let loaded = load(&path).unwrap();
        let expected: Recording = packets
            .iter()
            .map(|(time, packet)| (time - 10.0, packet.clone()))
            .collect();
        assert_eq!(loaded, expected);

        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 2]).unwrap();
        assert_eq!(load(&path).unwrap(), expected[..2]);
        std::fs::write(&path, b"something else entirely, not ours").unwrap();
        assert!(load(&path).is_err());

        let second = Recorder::create(&folder, 0.0).unwrap();
        assert_ne!(second.path, path);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn report_tells_a_still_room_from_movement() {
        let mut recording: Recording = vec![(0.0, Packet::Label("empty".into()))];
        for i in 0..6000 {
            let seconds = i as f64 * 0.02;
            if i == 3000 {
                recording.push((seconds, Packet::Label("moving".into())));
            }
            let swing = if i < 3000 { 0.0 } else { 20.0 };
            let tilted = 32 + (swing * (seconds * 4.0).sin()) as i32;
            let iq = format!("01{tilted:02x}").repeat(32) + &"0120".repeat(32);
            let line = format!("CSI,{},11,-60,-95,0,{iq}", i * 20);
            recording.push((seconds, line.into()));
        }
        let mut app = App::new(
            recorded("test", Vec::new(), 1.0),
            None,
            "unused".into(),
            None,
        );
        let rows = measure(&mut app, recording);
        assert_eq!(
            rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            ["empty", "moving"]
        );
        assert!(rows[0].still > 95.0 && rows[1].moving > 95.0);
        assert!((38.0..42.0).contains(&rows[0].seconds));
        assert!((45.0..55.0).contains(&rows[0].csi));
        assert!(report(&rows).contains("moving"));
    }
}
