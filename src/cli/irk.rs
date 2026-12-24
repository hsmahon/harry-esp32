use std::path::Path;

use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;

pub struct EnrolledDevice {
    pub name: String,
    pub irk: [u8; 16],
}

#[derive(Default)]
pub struct IrkRegistry {
    devices: Vec<EnrolledDevice>,
}

impl IrkRegistry {
    pub fn enroll(&mut self, device: EnrolledDevice) {
        if !device.name.is_empty()
            && !self.devices.iter().any(|d| {
                d.name == device.name || d.irk == device.irk || d.irk == reversed(&device.irk)
            })
        {
            self.devices.push(device);
        }
    }

    pub fn resolve(&self, mac: &str) -> Option<&str> {
        let bytes = decode_hex::<6>(mac.bytes())?;
        if bytes[0] & 0xc0 != 0x40 {
            return None;
        }
        let [a, b, c, d, e, f] = bytes;
        let mut matches = self.devices.iter().filter(|device| {
            ah(&device.irk, [a, b, c]) == [d, e, f]
                || ah(&reversed(&device.irk), [a, b, c]) == [d, e, f]
        });
        let device = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(&device.name)
    }
}

pub fn read_irks(data_dir: &Path) -> IrkRegistry {
    let mut registry = IrkRegistry::default();
    if let Ok(mut reader) = csv::Reader::from_path(data_dir.join("irks.csv")) {
        for (name, key) in reader.deserialize::<(String, String)>().flatten() {
            if let Some(irk) = parse_hex_irk(&key) {
                registry.enroll(EnrolledDevice {
                    name: name.trim().into(),
                    irk,
                });
            }
        }
    }
    registry
}

fn parse_hex_irk(text: &str) -> Option<[u8; 16]> {
    decode_hex(
        text.bytes()
            .filter(|&byte| !byte.is_ascii_whitespace() && !matches!(byte, b':' | b'-')),
    )
}

fn decode_hex<const N: usize>(mut hex: impl Iterator<Item = u8>) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    for byte in &mut bytes {
        let high = char::from(hex.next()?).to_digit(16)? as u8;
        let low = char::from(hex.next()?).to_digit(16)? as u8;
        *byte = (high << 4) | low;
    }
    hex.next().is_none().then_some(bytes)
}

fn reversed(irk: &[u8; 16]) -> [u8; 16] {
    let mut bytes = *irk;
    bytes.reverse();
    bytes
}

fn ah(irk: &[u8; 16], prand: [u8; 3]) -> [u8; 3] {
    let mut block = aes::Block::default();
    block[13..].copy_from_slice(&prand);
    Aes128::new(irk.into()).encrypt_block(&mut block);
    [block[13], block[14], block[15]]
}

pub fn generate_rpa(irk: &[u8; 16], mut prand: [u8; 3]) -> String {
    prand[0] = (prand[0] & 0x3f) | 0x40;
    prand
        .into_iter()
        .chain(ah(irk, prand))
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = "ec0234a357c8ad05341010a60a397d9b";

    #[test]
    fn bluetooth_core_ah_sample_data() {
        let irk = parse_hex_irk(EXAMPLE).unwrap();
        let mut registry = IrkRegistry::default();
        registry.enroll(EnrolledDevice {
            name: "Spec example".into(),
            irk,
        });
        assert_eq!(generate_rpa(&irk, [0x70, 0x81, 0x94]), "7081940dfbaa");
        assert_eq!(registry.resolve("7081940dfbaa"), Some("Spec example"));
        assert_eq!(registry.resolve("7081940dfbab"), None);
    }

    #[test]
    fn lsb_first_irk_resolves_and_dual_order_enrollment_is_deduplicated() {
        let mut registry = IrkRegistry::default();
        registry.enroll(EnrolledDevice {
            name: "LSB-first".into(),
            irk: parse_hex_irk("9b7d390aa610103405adc857a33402ec").unwrap(),
        });
        assert_eq!(registry.resolve("7081940dfbaa"), Some("LSB-first"));
        registry.enroll(EnrolledDevice {
            name: "MSB-first".into(),
            irk: parse_hex_irk(EXAMPLE).unwrap(),
        });
        assert_eq!(registry.devices.len(), 1);
        assert_eq!(registry.resolve("7081940dfbaa"), Some("LSB-first"));
    }

    #[test]
    fn only_resolves_well_formed_rpas_for_enrolled_keys() {
        let mut registry = IrkRegistry::default();
        let irk = [1; 16];
        registry.enroll(EnrolledDevice {
            name: "Phone".into(),
            irk,
        });
        for prand in [[0x10, 2, 3], [0x80, 5, 6], [0xff, 8, 9]] {
            let mac = generate_rpa(&irk, prand);
            assert_eq!(IrkRegistry::default().resolve(&mac), None);
            assert_eq!(registry.resolve(&mac), Some("Phone"));
            assert_eq!(registry.resolve(&generate_rpa(&[2; 16], prand)), None);
            for first in [0x00, 0x80, 0xc0] {
                assert_eq!(registry.resolve(&format!("{first:02x}{}", &mac[2..])), None);
            }
        }
        for invalid in ["", "40", "40zz00112233", "40001122334455"] {
            assert_eq!(registry.resolve(invalid), None);
        }
    }

    #[test]
    fn loads_enrollments_and_skips_invalid_or_duplicate_rows() {
        let dir = std::env::temp_dir().join(format!("espresense-irks-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let first = generate_rpa(&[1; 16], [0x00, 1, 2]);
        assert_eq!(read_irks(&dir).resolve(&first), None);
        std::fs::write(
            dir.join("irks.csv"),
            format!(
                "name,irk\n\n Phone , {} \nBad Key,no\nMissing Key\n,{}\nPhone,{}\n+                 Duplicate key,{}\nWatch, EC:02-34:A3 57:C8:AD:05:34:10:10:A6:0A:39:7D:9B \n",
                "01".repeat(16),
                "02".repeat(16),
                "02".repeat(16),
                "01".repeat(16),
            ),
        )
        .unwrap();
        let registry = read_irks(&dir);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(registry.devices.len(), 2);
        assert_eq!(registry.resolve(&first), Some("Phone"));
        assert_eq!(registry.resolve("7081940dfbaa"), Some("Watch"));
        assert_eq!(registry.resolve(&generate_rpa(&[2; 16], [0, 1, 2])), None);
    }
}
