use std::collections::HashMap;
use std::sync::OnceLock;

const REGISTRY: &str = "/usr/share/hwdata/oui.txt";

pub fn is_private(mac: &str) -> bool {
    u8::from_str_radix(&mac[..2], 16).is_ok_and(|byte| byte & 2 != 0)
}

pub fn hardware(mac: &str) -> Option<&'static str> {
    static NAMES: OnceLock<HashMap<String, String>> = OnceLock::new();
    let names = NAMES
        .get_or_init(|| parse_registry(&std::fs::read_to_string(REGISTRY).unwrap_or_default()));
    let id = &mac[..6];
    builtin(id).or_else(|| names.get(id).map(String::as_str))
}

pub fn likely_product(maker: &str) -> Option<&'static str> {
    let maker = maker.to_lowercase();
    let products = [
        ("ring", "Video doorbell, camera or alarm"),
        ("tesla", "Car, wall charger or Powerwall"),
        ("nest", "Thermostat, camera or doorbell"),
        ("google", "Speaker, Chromecast, Nest device or phone"),
        ("amazon", "Echo, Fire TV, Kindle or Blink camera"),
        ("arlo", "Security camera"),
        ("wyze", "Camera or smart plug"),
        ("espressif", "Smart home gadget built on an ESP chip"),
        ("tuya", "Smart plug, bulb or switch"),
        ("sonos", "Speaker"),
        ("roku", "TV or streaming stick"),
        ("ecobee", "Thermostat"),
        ("philips", "Smart light or appliance"),
        ("signify", "Smart light"),
        ("irobot", "Robot vacuum"),
        ("nintendo", "Game console"),
        ("sony", "PlayStation, TV or phone"),
        ("vizio", "TV"),
        ("brother", "Printer"),
        ("canon", "Printer or camera"),
        ("seiko epson", "Printer"),
        ("raspberry", "Raspberry Pi computer"),
        ("apple", "iPhone, iPad, Mac, Watch or HomePod"),
        ("intel", "Laptop or PC"),
        ("chamberlain", "Garage door opener"),
        ("murata", "Wi-Fi chip used in many gadgets"),
    ];
    products
        .iter()
        .find(|(name, _)| {
            maker.split_whitespace().any(|word| word == *name) || maker.starts_with(name)
        })
        .map(|(_, product)| *product)
}

fn parse_registry(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|line| line.split_once("(base 16)"))
        .map(|(id, name)| {
            let name = name.split(',').next().unwrap_or_default();
            let short: Vec<&str> = name.split_whitespace().take(2).collect();
            (id.trim().to_lowercase(), short.join(" "))
        })
        .collect()
}

pub fn bluetooth(id: &str) -> Option<&'static str> {
    Some(match id {
        "02b2" => "Oura",
        "004c" => "Apple",
        "0075" => "Samsung",
        "00e0" => "Google",
        "0006" => "Microsoft",
        "0059" => "Nordic",
        "02e5" => "Espressif",
        "0087" => "Garmin",
        "009e" => "Bose",
        "012d" => "Sony",
        "0046" => "MediaTek",
        "000f" => "Broadcom",
        "000a" => "Qualcomm",
        "0002" => "Intel",
        "038f" => "Xiaomi",
        "0157" => "Anhui Huami/Amazfit",
        "00d2" => "Dialog",
        "0131" => "Cypress",
        "067c" => "Tile/Life360",
        "0078" => "Nike",
        "00c4" => "LG",
        "0171" => "Amazon",
        "0310" => "Fitbit",
        _ => return None,
    })
}

fn builtin(id: &str) -> Option<&'static str> {
    Some(match id {
        "20c047" => "Verizon",
        "00095b" | "000fb5" | "00146c" | "001e2a" | "001f33" | "00223f" | "0024b2" | "0026f2"
        | "0836c9" | "100d7f" | "10da43" | "28c68e" | "2cb05d" | "30469a" | "3498b5" | "4494fc"
        | "504a6e" | "54077d" | "6cb0ce" | "744401" | "803f5d" | "841b5e" | "8c3bad" | "941865"
        | "9c3dcf" | "a021b7" | "a040a0" | "a42b8c" | "b03956" | "b07fb9" | "c03f0e" | "c40415"
        | "cc40d0" | "dcef09" | "e0469a" | "e091f5" | "e4f4c6" | "f8e438" => "Netgear",
        "14cc20" | "18d6c7" | "1cfa68" | "30de4b" | "50c7bf" | "5c899a" | "6032b1" | "98ded0"
        | "a42bb0" | "b04e26" | "b09575" | "c025e9" | "d80d17" | "e8de27" | "ec086b" | "f8d111" => {
            "TP-Link"
        }
        "04d9f5" | "0c9d92" | "107b44" | "1c872c" | "2cfda1" | "38d547" | "4cedfb" | "50465d"
        | "60a44c" | "ac220b" | "b06ebf" | "d017c2" | "e03f49" | "f4f26d" | "fc3497" => "Asus",
        "00156d" | "002722" | "0418d6" | "18e829" | "245a4c" | "44d9e7" | "68d79a" | "7483c2"
        | "788a20" | "802aa8" | "b4fbe4" | "dc9fdb" | "e063da" | "f09fc2" | "fcecda" => "Ubiquiti",
        "000c85" | "001759" | "001aa1" | "001b0c" | "00235d" | "0024c4" | "28940f" | "3c08f6"
        | "588d09" | "64168d" | "84b802" | "a0e0af" | "c89c1d" | "d48cb5" | "e4d3f1" | "f87b20" => {
            "Cisco"
        }
        "001dce" | "203d66" | "4432c8" | "94ccb9" | "a811fc" | "ccd281" | "d4aa5f" | "e83f67"
        | "f82fa8" => "Arris",
        "000ce5" | "001570" | "20107a" => "Motorola",
        "001cb3" | "001ec2" | "002500" | "28cfe9" | "3c15c2" | "40a6d9" | "5cadcf" | "68967b"
        | "70cd60" | "78ca39" | "8c8590" | "98b8e3" | "a4b197" | "bc52b7" | "d0a637" | "e0b9ba"
        | "f0d1a9" => "Apple",
        "20dfb9" | "3c5a37" | "546009" | "70ee50" | "94eb2c" | "d8eb46" | "f4f5d8" | "f88fca" => {
            "Google"
        }
        "0017a4" | "14cb19" | "1cc1de" | "288023" | "3863bb" | "6cc217" | "9cb654" | "b4b52f"
        | "d4c9ef" | "f0921c" => "HP",
        "002662" | "109fe9" | "20e52a" | "404e36" | "649899" | "70f220" => "Actiontec",
        "000625" | "000c41" | "001217" | "0014bf" | "001a70" | "002129" | "00259c" | "20aa4b"
        | "58ef68" | "6038e0" | "687f74" | "94103e" | "c05627" | "e89f80" => "Linksys",
        "000d88" | "000f3d" | "001195" | "001346" | "001b11" | "001cf0" | "001e58" | "14d64d"
        | "1c7ee5" | "28107b" | "340804" | "78542e" | "9094e4" | "b8a386" | "c8be19" | "ccb255"
        | "e46f13" | "ec2280" | "f07d68" => "D-Link",
        "001132" | "9009d0" => "Synology",
        "44650d" | "50dce7" | "6837e9" | "74c246" | "ac63be" | "b47c9c" | "fca183" => "Amazon",
        "0012fb" | "001d25" | "0021d1" | "244b81" | "30cda7" | "5001bb" | "6c2f2c" | "8425db"
        | "980c82" | "ac5f3e" | "bc8ccd" | "d022be" | "e47cf9" | "f8042e" => "Samsung",
        "0013e8" | "001b77" | "28b2bd" | "3ca9f4" | "8c8d28" | "ac2b6e" => "Intel",
        "240ac4" | "2462ab" | "246f28" | "30aea4" | "3c71bf" | "5443b2" | "5ccf7f" | "600194"
        | "68c63a" | "7c9ebd" | "840d8e" | "8caab5" | "9097d5" | "94b97e" | "a020a6" | "ac67b2"
        | "b4e62d" | "bcddc2" | "c44f33" | "cc50e3" | "d8a01d" | "dc4f22" | "e09806" | "e8db84"
        | "ecfabc" | "f008d1" | "fcf5c4" => "Espressif",
        "101331" | "589835" | "80cc9c" | "a0b4a5" | "dc15c8" | "e8377a" | "f81edf" => "Technicolor",
        "3c81d8" | "7c03d8" | "d48564" => "Sagemcom",
        "10bef5" | "386b1c" | "88f7c7" => "Sercomm",
        "0019cb" | "0023f8" | "404a03" | "4c9eff" | "5067f0" | "5cf4ab" | "a0e4cb" | "bccf4f" => {
            "Zyxel"
        }
        "001392" | "24792a" | "74911a" | "c4108a" | "d838fc" | "ec58ea" => "Ruckus",
        "000b86" | "001a1e" | "00246c" | "04bd88" | "186472" | "204c03" | "24dec6" | "3817c3"
        | "6cf37f" | "84d47e" | "9c1c12" | "a8bd27" | "b45d50" | "d8c7c8" | "f05c19" => "Aruba",
        "00180a" | "3456fe" | "881544" | "ac17c8" | "e0553d" | "e0cbbc" => "Meraki",
        "000c42" | "085531" | "18fd74" | "488f5a" | "4c5e0c" | "64d154" | "6c3b6b" | "744d28"
        | "789a18" | "b869f4" | "cc2de0" | "d401c3" | "dc2c6e" | "e48d8c" => "MikroTik",
        "001882" | "001e10" | "00259e" | "00e0fc" | "101b54" | "283ce4" | "308730" | "346bd3"
        | "4846fb" | "548998" | "708a09" | "78d752" | "84a8e4" | "98e7f4" | "ace215" | "c8d15e"
        | "d07ab5" | "dcd2fc" | "e0247f" | "e8cd2d" | "f4c714" => "Huawei",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_registry_and_private_addresses() {
        let names = parse_registry(
            "28-6F-B9   (hex)\t\tNokia\n286FB9     (base 16)\t\tNokia Shanghai Bell Co., Ltd.\n",
        );
        assert_eq!(names["286fb9"], "Nokia Shanghai");
        assert!(is_private("da5056000000") && !is_private("20c047aabbcc"));
        assert_eq!(hardware("20c047aabbcc"), Some("Verizon"));
        assert_eq!(
            likely_product("Ring LLC"),
            Some("Video doorbell, camera or alarm")
        );
        assert_eq!(likely_product("Unheard Of"), None);
    }
}
