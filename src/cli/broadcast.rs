#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Owner {
    Near,
    Away,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tracker {
    pub kind: &'static str,
    pub owner: Owner,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Broadcast {
    pub name: String,
    pub tx_power: Option<i32>,
    pub vendor_id: String,
    pub services: Vec<String>,
    pub category: Option<&'static str>,
    pub tracker: Option<Tracker>,
}

impl Broadcast {
    pub fn parse(payload: &[u8]) -> Self {
        let mut broadcast = Self::default();
        let mut rest = payload;
        while let [length, tail @ ..] = rest {
            let length = *length as usize;
            if length == 0 {
                rest = tail;
                continue;
            }
            let Some((field, tail)) = tail.split_at_checked(length) else {
                break;
            };
            broadcast.read(field[0], &field[1..]);
            rest = tail;
        }
        broadcast
    }

    fn read(&mut self, kind: u8, data: &[u8]) {
        match (kind, data) {
            (0x09, _) => self.name = readable(data),
            (0x08, _) if self.name.is_empty() => self.name = readable(data),
            (0x0a, [power, ..]) => self.tx_power = Some(*power as i8 as i32),
            (0x02 | 0x03, _) => data
                .as_chunks::<2>()
                .0
                .iter()
                .for_each(|id| self.add_service(short_id(id), &[])),
            (0x06 | 0x07, _) => data.as_chunks::<16>().0.iter().for_each(|id| {
                let id: Vec<u8> = id.iter().rev().copied().collect();
                self.list_service(long_id(&id));
            }),
            (0x16, [low, high, data @ ..]) => self.add_service(short_id(&[*low, *high]), data),
            (0x19, [low, high, ..]) => {
                self.category = appearance(u16::from_le_bytes([*low, *high])).or(self.category)
            }
            (0xff, [low, high, data @ ..]) => {
                self.vendor_id = format!("{high:02x}{low:02x}");
                if self.vendor_id == "004c" {
                    self.read_apple(data);
                }
            }
            _ => {}
        }
    }

    fn list_service(&mut self, id: String) {
        if !self.services.contains(&id) {
            self.services.push(id);
        }
    }

    fn add_service(&mut self, id: u16, data: &[u8]) {
        self.list_service(format!("{id:04x}"));
        let found = match (id, data) {
            (0xfcb2, [_, flags, ..]) => Some(("Tracker", away_if(flags & 1 == 0))),
            (0xfeaa, [0x40, ..]) => Some(("Google tag", Owner::Near)),
            (0xfeaa, [0x41, ..]) => Some(("Google tag", Owner::Away)),
            (0xfd5a, [state, ..]) if state & 0xf8 == 0x10 => {
                Some(("SmartTag", away_if((1..=3).contains(&(state & 7)))))
            }
            (0xfeed | 0xfd84, _) => Some(("Tile", Owner::Unknown)),
            (0xfe33, _) => Some(("Chipolo", Owner::Unknown)),
            _ => None,
        };
        let is_better = |owner| {
            self.tracker
                .is_none_or(|known| known.owner == Owner::Unknown && owner != Owner::Unknown)
        };
        if let Some((kind, owner)) = found.filter(|(_, owner)| is_better(*owner)) {
            self.tracker = Some(Tracker { kind, owner });
        }
        let category = match id {
            0x180d => "Heart rate",
            0x1812 => "Input",
            0x1816 | 0x1818 => "Bike sensor",
            0x1826 => "Fitness",
            0x181a => "Sensor",
            0xfe2c => "Fast Pair",
            0xfff6 => "Matter",
            _ => return,
        };
        self.category = self.category.or(Some(category));
    }

    fn read_apple(&mut self, mut data: &[u8]) {
        while let [kind, length, tail @ ..] = data {
            let Some((message, tail)) = tail.split_at_checked(*length as usize) else {
                return;
            };
            match (kind, message) {
                (0x02, [.., power]) if message.len() == 21 => {
                    self.tx_power = Some(*power as i8 as i32);
                    self.category = Some("iBeacon");
                }
                (0x06, _) => self.category = Some("HomeKit"),
                (0x07, _) => self.category = Some("Earbuds"),
                (0x09, _) => self.category = Some("AirPlay"),
                (0x12, [status, ..]) => {
                    let owner = away_if(*length == 0x19);
                    let kind = match status >> 4 & 3 {
                        1 => "AirTag",
                        2 => "Find My item",
                        3 => "AirPods",
                        _ => return,
                    };
                    self.tracker = Some(Tracker { kind, owner });
                }
                _ => {}
            }
            data = tail;
        }
    }
}

fn away_if(is_away: bool) -> Owner {
    if is_away {
        Owner::Away
    } else {
        Owner::Near
    }
}

fn readable(bytes: &[u8]) -> String {
    let text: String = String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| !c.is_control() && *c != '\u{fffd}')
        .collect();
    text.trim().into()
}

fn short_id(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn long_id(bytes: &[u8]) -> String {
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ]
    .join("-")
}

fn appearance(value: u16) -> Option<&'static str> {
    Some(match (value >> 6, value & 0x3f) {
        (1, _) => "Phone",
        (2, _) => "Computer",
        (3, _) => "Watch",
        (4, _) => "Clock",
        (5, _) => "Display",
        (6, _) => "Remote",
        (7, _) => "Glasses",
        (8 | 9, _) => "Tag",
        (10, _) => "Media",
        (12, _) => "Thermometer",
        (13, _) => "Heart rate",
        (15, 1) => "Keyboard",
        (15, 2) => "Mouse",
        (15, 3 | 4) => "Gamepad",
        (15, _) => "Input",
        (33, _) => "Speaker",
        (37, _) => "Headphones",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker(payload: &[u8]) -> Option<(&'static str, Owner)> {
        Broadcast::parse(payload)
            .tracker
            .map(|tracker| (tracker.kind, tracker.owner))
    }

    fn find_my(status: u8) -> Vec<u8> {
        [&[0x1e, 0xff, 0x4c, 0, 0x12, 0x19, status][..], &[7; 24]].concat()
    }

    #[test]
    fn recognizes_trackers_and_their_owners() {
        assert_eq!(tracker(&find_my(0x10)), Some(("AirTag", Owner::Away)));
        assert_eq!(tracker(&find_my(0xd0)), Some(("AirTag", Owner::Away)));
        assert_eq!(tracker(&find_my(0x20)), Some(("Find My item", Owner::Away)));
        assert_eq!(tracker(&find_my(0x30)), Some(("AirPods", Owner::Away)));
        assert_eq!(tracker(&find_my(0x00)), None);
        let near = [7, 0xff, 0x4c, 0, 0x12, 2, 0x10, 1];
        assert_eq!(tracker(&near), Some(("AirTag", Owner::Near)));
        for status in [0xa4, 0xa5, 0xac] {
            assert_eq!(
                tracker(&[7, 0xff, 0x4c, 0, 0x12, 2, status, 0]),
                Some(("Find My item", Owner::Near))
            );
        }
        let earbuds = [
            &[0x1a, 0xff, 0x4c, 0, 0x12, 2, 0xa4, 0, 7, 0x11][..],
            &[6; 17],
        ]
        .concat();
        let earbuds = Broadcast::parse(&earbuds);
        assert_eq!(earbuds.category, Some("Earbuds"));
        assert_eq!(earbuds.tracker.unwrap().owner, Owner::Near);
        for (state, owner) in [
            (0x11, Owner::Away),
            (0x12, Owner::Away),
            (0x13, Owner::Away),
            (0x15, Owner::Near),
        ] {
            assert_eq!(
                tracker(&[4, 0x16, 0x5a, 0xfd, state]),
                Some(("SmartTag", owner))
            );
        }
        assert_eq!(
            tracker(&[4, 0x16, 0xaa, 0xfe, 0x40]),
            Some(("Google tag", Owner::Near))
        );
        assert_eq!(
            tracker(&[4, 0x16, 0xaa, 0xfe, 0x41]),
            Some(("Google tag", Owner::Away))
        );
        assert_eq!(tracker(&[4, 0x16, 0xaa, 0xfe, 0x10]), None);
        assert_eq!(
            tracker(&[5, 0x16, 0xb2, 0xfc, 1, 1]),
            Some(("Tracker", Owner::Near))
        );
        assert_eq!(
            tracker(&[5, 0x16, 0xb2, 0xfc, 1, 0]),
            Some(("Tracker", Owner::Away))
        );
        assert_eq!(
            tracker(&[3, 0x03, 0xed, 0xfe]),
            Some(("Tile", Owner::Unknown))
        );
    }

    #[test]
    fn reads_names_services_and_categories() {
        let payload = [
            &[2, 1, 6, 3, 0x03, 0x0d, 0x18, 3, 0x19, 0xc1, 0x03][..],
            &[2, 0x0a, 0xf4, 6, 0x09, b'K', b'e', b'y', b's', 0],
        ]
        .concat();
        let broadcast = Broadcast::parse(&payload);
        assert_eq!(broadcast.name, "Keys");
        assert_eq!(broadcast.tx_power, Some(-12));
        assert_eq!(broadcast.services, ["180d"]);
        assert_eq!(broadcast.category, Some("Keyboard"));
        let whoop = Broadcast::parse(&[
            17, 0x07, 0x8a, 0xf5, 0x75, 0x58, 0x2d, 0x00, 0xce, 0x93, 0x33, 0x40, 0xe1, 0xcc, 0x01,
            0x00, 0x4b, 0xfd,
        ]);
        assert_eq!(whoop.services, ["fd4b0001-cce1-4033-93ce-002d5875f58a"]);
    }

    #[test]
    fn survives_every_truncation_and_random_payloads() {
        use rand::{rngs::StdRng, Rng, SeedableRng};
        let full = find_my(0x10);
        for end in 0..full.len() {
            assert_eq!(tracker(&full[..end]), None);
        }
        let mut rng = StdRng::seed_from_u64(1);
        for _ in 0..20_000 {
            let payload: Vec<u8> = (0..rng.gen_range(0..63)).map(|_| rng.gen()).collect();
            Broadcast::parse(&payload);
        }
    }
}
