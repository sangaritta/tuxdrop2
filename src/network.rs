//! Whether this computer's network hangs on Wi-Fi alone. That matters because
//! an AirDrop search can take the Wi-Fi card away, and everything that needs
//! the network with it.

use std::path::Path;

/// True when the only way out is a wireless interface.
pub fn only_wifi() -> bool {
    let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    judge(&routes, |interface| {
        let sys = Path::new("/sys/class/net").join(interface);
        if sys.join("wireless").exists() || sys.join("phy80211").exists() {
            Kind::Wireless
        } else if sys.join("device").exists() {
            Kind::Wired
        } else {
            Kind::Virtual
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Wireless,
    Wired,
    /// Tunnels and bridges: they ride on one of the others.
    Virtual,
}

/// `routes` is `/proc/net/route`.
fn judge(routes: &str, kind: impl Fn(&str) -> Kind) -> bool {
    let kinds: Vec<Kind> = routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let interface = fields.next()?;
            let default = fields.next()? == "00000000";
            default.then(|| kind(interface))
        })
        .collect();
    kinds.contains(&Kind::Wireless) && !kinds.contains(&Kind::Wired)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(interface: &str) -> Kind {
        match &interface[..1] {
            "w" => Kind::Wireless,
            "e" => Kind::Wired,
            _ => Kind::Virtual,
        }
    }

    fn table(defaults: &[&str]) -> String {
        let mut out = "Iface Destination Gateway\n".to_owned();
        for interface in defaults {
            out += &format!("{interface} 00000000 0101000A\n");
        }
        out + "eth9 0001000A 00000000\n"
    }

    #[test]
    fn a_cable_beside_wifi_means_airdrop_costs_nothing() {
        assert!(judge(&table(&["wlan0"]), kind));
        assert!(judge(&table(&["tun0", "wlan0"]), kind));
        assert!(!judge(&table(&["enp7s0", "wlan0"]), kind));
        assert!(!judge(&table(&["enp7s0"]), kind));
        assert!(!judge(&table(&[]), kind));
    }
}
