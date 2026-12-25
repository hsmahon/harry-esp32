const LONGEST_FRAME: usize = 200;
const LONGEST_LINE: usize = 4096;

#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    Text(String),
    Frame(Vec<u8>),
    Label(String),
}

impl Packet {
    pub fn wire_size(&self) -> usize {
        match self {
            Packet::Text(line) => line.len() + 1,
            Packet::Frame(body) => body.len() + 5,
            Packet::Label(_) => 0,
        }
    }
}

impl From<String> for Packet {
    fn from(line: String) -> Self {
        Packet::Text(line)
    }
}

impl From<&str> for Packet {
    fn from(line: &str) -> Self {
        Packet::Text(line.into())
    }
}

#[derive(Default)]
pub struct Splitter {
    buffer: Vec<u8>,
    in_frame: bool,
}

impl Splitter {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Packet> {
        let mut packets = Vec::new();
        for &byte in bytes {
            match (self.in_frame, byte) {
                (true, 0) if self.buffer.is_empty() => {}
                (true, 0) => match decode(&self.buffer) {
                    Some(body) => {
                        packets.push(Packet::Frame(body));
                        self.buffer.clear();
                        self.in_frame = false;
                    }
                    None => self.recover_text(&mut packets, true),
                },
                (false, 0) => {
                    self.recover_text(&mut packets, true);
                    self.in_frame = true;
                }
                (false, b'\n') => self.recover_text(&mut packets, true),
                _ => self.buffer.push(byte),
            }
            if self.in_frame && self.buffer.len() > LONGEST_FRAME {
                self.recover_text(&mut packets, false);
                self.in_frame = false;
            } else if self.buffer.len() > LONGEST_LINE {
                self.buffer.clear();
            }
        }
        packets
    }

    fn recover_text(&mut self, packets: &mut Vec<Packet>, is_complete: bool) {
        let bytes = std::mem::take(&mut self.buffer);
        let mut lines: Vec<&[u8]> = bytes.split(|&byte| byte == b'\n').collect();
        if !is_complete {
            self.buffer = lines.pop().unwrap_or_default().to_vec();
        }
        for line in lines {
            let line = String::from_utf8_lossy(line);
            let line = line.trim_end_matches('\r');
            if !line.is_empty() {
                packets.push(line.into());
            }
        }
    }
}

fn decode(coded: &[u8]) -> Option<Vec<u8>> {
    let mut plain = Vec::with_capacity(coded.len());
    let mut at = 0;
    while at < coded.len() {
        let next = at + coded[at] as usize;
        plain.extend(coded.get(at + 1..next)?);
        if next < coded.len() && coded[at] != 0xff {
            plain.push(0);
        }
        at = next;
    }
    let body = plain.len().checked_sub(2).filter(|&length| length > 0)?;
    let sum = u16::from_le_bytes([plain[body], plain[body + 1]]);
    plain.truncate(body);
    (checksum(&plain) == sum).then_some(plain)
}

fn checksum(bytes: &[u8]) -> u16 {
    !bytes.iter().fold(0xffff, |sum, byte| {
        (0..8).fold(sum ^ *byte as u16, |sum, _| {
            sum >> 1 ^ if sum & 1 == 1 { 0x8408 } else { 0 }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(body: &[u8]) -> Vec<u8> {
        let plain = [body, &checksum(body).to_le_bytes()].concat();
        let mut wire = vec![0];
        for part in plain.split(|&byte| byte == 0) {
            wire.push(part.len() as u8 + 1);
            wire.extend(part);
        }
        wire.push(0);
        wire
    }

    #[test]
    fn checksum_matches_the_esp32_rom() {
        assert_eq!(checksum(b"123456789"), 0x906e);
    }

    #[test]
    fn frames_and_text_share_the_link_in_any_chunks() {
        let body = [1, 0, 0, 7, b'\n', 255, 0];
        let wire = [
            b"BOOT\r\n".to_vec(),
            encode(&body),
            encode(&[2]),
            b"LIVE,1\n".to_vec(),
        ]
        .concat();
        let expected = [
            "BOOT".into(),
            Packet::Frame(body.to_vec()),
            Packet::Frame(vec![2]),
            "LIVE,1".into(),
        ];
        for size in 1..=wire.len() {
            let mut splitter = Splitter::default();
            let packets: Vec<Packet> = wire.chunks(size).flat_map(|c| splitter.push(c)).collect();
            assert_eq!(packets, expected, "chunks of {size}");
        }
    }

    #[test]
    fn one_lost_or_changed_byte_never_hides_later_data() {
        let frame = encode(&[1, 0, 9, 8, 7]);
        for at in 0..frame.len() {
            for damage in [None, Some(0), Some(0x55)] {
                let mut wire = frame.clone();
                match damage {
                    None => drop(wire.remove(at)),
                    Some(byte) if wire[at] != byte => wire[at] = byte,
                    Some(_) => continue,
                }
                wire.extend(b"SCAN,1\n");
                wire.extend(encode(&[5]));
                wire.extend(encode(&[6]));
                wire.extend(b"SCAN,2\n".repeat(40));
                let packets = Splitter::default().push(&wire);
                assert!(packets.contains(&Packet::Frame(vec![6])), "{at} {damage:?}");
                assert!(packets.contains(&"SCAN,2".into()), "{at} {damage:?}");
                assert!(!packets
                    .iter()
                    .any(|p| matches!(p, Packet::Frame(body) if ![&[1, 0, 9, 8, 7][..], &[5], &[6]].contains(&&body[..]))));
            }
        }
    }

    #[test]
    fn stray_zeros_before_boot_do_not_hide_it() {
        let wire = [
            &b"\x80\x00\xf3garbage\r\nBOOT\n"[..],
            &b"LIVE,1\n".repeat(40),
        ]
        .concat();
        assert!(Splitter::default().push(&wire).contains(&"BOOT".into()));
    }
}
