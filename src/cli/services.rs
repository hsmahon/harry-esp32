pub fn port_name(port: u16) -> &'static str {
    match port {
        22 => "SSH remote login",
        23 => "Telnet remote login",
        53 => "DNS",
        80 => "Web page (HTTP)",
        139 | 445 => "File sharing (SMB)",
        443 => "Secure web page (HTTPS)",
        554 => "Video stream (RTSP)",
        631 => "Printing (IPP)",
        1883 => "Smart home messages (MQTT)",
        5000 | 7000 => "AirPlay or web service",
        8008 | 8009 => "Google Cast",
        8080 => "Web page (HTTP, alternate)",
        8443 => "Secure web page (HTTPS, alternate)",
        9100 => "Printer",
        62078 => "iPhone or iPad sync",
        _ => "Unknown service",
    }
}

pub fn announced_name(service: &str) -> &str {
    match service.split('.').next().unwrap_or(service) {
        "_airplay" => "AirPlay video",
        "_raop" => "AirPlay audio",
        "_googlecast" => "Google Cast",
        "_hap" => "Apple HomeKit",
        "_matter" | "_matterc" => "Matter smart home",
        "_ipp" | "_ipps" | "_printer" | "_pdl-datastream" => "Printing",
        "_spotify-connect" => "Spotify Connect",
        "_sonos" => "Sonos",
        "_smb" => "File sharing",
        "_ssh" | "_sftp-ssh" => "SSH remote login",
        "_http" => "Web page",
        "_companion-link" => "Apple device link",
        "_homeassistant" | "_home-assistant" => "Home Assistant",
        "_amzn-wplay" => "Amazon Fire TV",
        _ => service,
    }
}

pub fn bluetooth_name(uuid: &str) -> Option<&'static str> {
    Some(match uuid {
        "1800" => "Generic Access",
        "1801" => "Generic Attribute",
        "1805" => "Current Time",
        "180a" => "Device Information",
        "180d" => "Heart Rate",
        "180f" => "Battery",
        "1812" => "Keyboard, mouse or remote",
        "1816" => "Cycling Speed and Cadence",
        "181a" => "Environmental Sensing",
        "181c" => "User Data",
        "1826" => "Fitness Machine",
        "2a00" => "Device name",
        "2a01" => "Appearance",
        "2a04" => "Preferred connection settings",
        "2a05" => "Service changed",
        "2a19" => "Battery level",
        "2a24" => "Model",
        "2a25" => "Serial number",
        "2a26" => "Firmware",
        "2a27" => "Hardware",
        "2a28" => "Software",
        "2a29" => "Manufacturer",
        "2a2b" => "Current time",
        "2a37" => "Heart rate measurement",
        "2a38" => "Body sensor location",
        "2a50" => "Product ID",
        "fdb0" | "fdb1" => "Oura",
        "fd4b0001-cce1-4033-93ce-002d5875f58a" => "WHOOP",
        "fcb2" => "Tracker (shared standard)",
        "fd5a" => "Samsung SmartTag",
        "fd84" | "feed" => "Tile",
        "fe2c" => "Google Fast Pair",
        "fe33" => "Chipolo",
        "feaa" => "Google Find Hub or Eddystone",
        "fff6" => "Matter setup",
        "fe59" => "Firmware update (Nordic)",
        "7905f431-b5ce-4e99-a40f-4b1e122d00d0" => "Apple notifications",
        "89d3502b-0f36-433a-8ef4-c502ad55f8dc" => "Apple media control",
        "d0611e78-bbb4-4591-a5f8-487910ae4366" => "Apple Continuity",
        "9fa480e0-4967-4542-9390-d343dc5d04ae" => "Apple Nearby",
        _ => return None,
    })
}

pub fn describe(uuid: &str) -> String {
    bluetooth_name(uuid).map_or_else(
        || format!("Custom {uuid}"),
        |name| format!("{name} ({uuid})"),
    )
}

pub fn permissions(bits: u8) -> String {
    let names = [
        (0x02, "read"),
        (0x04 | 0x08, "write"),
        (0x10 | 0x20, "notify"),
    ];
    names
        .iter()
        .filter(|(mask, _)| bits & mask != 0)
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn decode(uuid: &str, bytes: &[u8]) -> String {
    if let ("2a19", [level, ..]) = (uuid, bytes) {
        return format!("{level}%");
    }
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches('\0');
    if !text.is_empty() && !text.contains(|c: char| c.is_control() || c == '\u{fffd}') {
        return text.into();
    }
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_readable() {
        assert_eq!(decode("2a19", &[87]), "87%");
        assert_eq!(decode("2a24", b"iPhone15,2\0"), "iPhone15,2");
        assert_eq!(decode("2a01", &[0x40, 0x00, 0xff]), "40 00 ff");
        assert_eq!(permissions(0x12), "read, notify");
        assert_eq!(announced_name("_airplay._tcp.local"), "AirPlay video");
        assert_eq!(announced_name("_new._tcp.local"), "_new._tcp.local");
        assert_eq!(describe("180f"), "Battery (180f)");
    }
}
