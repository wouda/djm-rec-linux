use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProDjInterface {
    pub name: String,
    pub ip: Ipv4Addr,
    pub prefix_len: u8,
    pub broadcast: Ipv4Addr,
    pub mac: [u8; 6],
    pub is_wireless: bool,
}

impl ProDjInterface {
    pub fn contains_peer(&self, peer: Ipv4Addr) -> bool {
        let mask = prefix_to_mask(self.prefix_len);
        (u32::from(self.ip) & mask) == (u32::from(peer) & mask)
    }
}

fn prefix_to_mask(prefix_len: u8) -> u32 {
    if prefix_len == 0 {
        0
    } else if prefix_len >= 32 {
        u32::MAX
    } else {
        !0u32 << (32 - prefix_len)
    }
}

fn compute_broadcast(ip: Ipv4Addr, prefix_len: u8) -> Ipv4Addr {
    let mask = prefix_to_mask(prefix_len);
    Ipv4Addr::from((u32::from(ip) & mask) | !mask)
}

fn read_mac_address(ifname: &str) -> [u8; 6] {
    let path = format!("/sys/class/net/{}/address", ifname);
    if let Ok(raw) = std::fs::read_to_string(path) {
        let parts: Vec<u8> = raw
            .trim()
            .split(':')
            .filter_map(|hex| u8::from_str_radix(hex, 16).ok())
            .collect();
        if parts.len() == 6 {
            return [parts[0], parts[1], parts[2], parts[3], parts[4], parts[5]];
        }
    }
    [0x02, 0x00, 0x64, 0x6A, 0x6D, 0x01]
}

fn is_wireless_interface(ifname: &str) -> bool {
    Path::new(&format!("/sys/class/net/{}/wireless", ifname)).exists()
        || ifname.starts_with("wl")
}

/// Enumerates active IPv4 network interfaces on Linux.
pub fn list_ipv4_interfaces() -> Vec<ProDjInterface> {
    let mut result = Vec::new();
    let Ok(output) = Command::new("ip")
        .args(["-4", "-o", "addr", "show"])
        .output()
    else {
        return result;
    };
    let Ok(stdout) = String::from_utf8(output.stdout) else {
        return result;
    };

    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let ifname = parts[1].trim_end_matches(':');
        if ifname == "lo" {
            continue;
        }
        let Some(inet_pos) = parts.iter().position(|&p| p == "inet") else {
            continue;
        };
        let Some(cidr) = parts.get(inet_pos + 1) else {
            continue;
        };
        let mut split = cidr.split('/');
        let Ok(ip) = split.next().unwrap_or("").parse::<Ipv4Addr>() else {
            continue;
        };
        let prefix_len = split
            .next()
            .and_then(|p| p.parse::<u8>().ok())
            .unwrap_or(24);
        if ip.is_loopback() {
            continue;
        }
        // Exclude local DJM-Box-Booth hotspot gateway
        if ip == Ipv4Addr::new(10, 42, 0, 1) {
            continue;
        }
        let broadcast = parts
            .iter()
            .position(|&p| p == "brd")
            .and_then(|pos| parts.get(pos + 1))
            .and_then(|b| b.parse::<Ipv4Addr>().ok())
            .unwrap_or_else(|| compute_broadcast(ip, prefix_len));

        result.push(ProDjInterface {
            name: ifname.to_string(),
            ip,
            prefix_len,
            broadcast,
            mac: read_mac_address(ifname),
            is_wireless: is_wireless_interface(ifname),
        });
    }

    result
}

/// Selects the best Ethernet interface for Pro DJ Link TX.
/// Never selects Wi-Fi or the local booth hotspot when `preferred == "auto"`.
pub fn select_prodj_interface(
    interfaces: &[ProDjInterface],
    preferred: &str,
    peer_ip: Option<Ipv4Addr>,
) -> Option<ProDjInterface> {
    if !preferred.is_empty() && preferred != "auto" {
        return interfaces.iter().find(|i| i.name == preferred).cloned();
    }

    // 1. Wired Ethernet interface whose subnet contains the discovered Pro DJ Link peer
    if let Some(peer) = peer_ip {
        if let Some(matched) = interfaces
            .iter()
            .find(|i| !i.is_wireless && i.contains_peer(peer))
        {
            return Some(matched.clone());
        }
    }

    // 2. Wired Ethernet interface on link-local 169.254.0.0/16 or Pioneer 192.168.x.x
    if let Some(wired_ll) = interfaces
        .iter()
        .find(|i| !i.is_wireless && i.ip.octets()[0] == 169 && i.ip.octets()[1] == 254)
    {
        return Some(wired_ll.clone());
    }

    // 3. Any wired Ethernet interface
    interfaces.iter().find(|i| !i.is_wireless).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_select_prodj_interface_prefers_wired_peer_subnet_over_wifi() {
        let ifaces = vec![
            ProDjInterface {
                name: "wlan0".to_string(),
                ip: Ipv4Addr::new(192, 168, 1, 50),
                prefix_len: 24,
                broadcast: Ipv4Addr::new(192, 168, 1, 255),
                mac: [0x11; 6],
                is_wireless: true,
            },
            ProDjInterface {
                name: "enp3s0".to_string(),
                ip: Ipv4Addr::new(169, 254, 10, 5),
                prefix_len: 16,
                broadcast: Ipv4Addr::new(169, 254, 255, 255),
                mac: [0x22; 6],
                is_wireless: false,
            },
        ];

        let selected =
            select_prodj_interface(&ifaces, "auto", Some(Ipv4Addr::new(169, 254, 42, 1)))
                .expect("should pick enp3s0");
        assert_eq!(selected.name, "enp3s0");
        assert_eq!(selected.broadcast, Ipv4Addr::new(169, 254, 255, 255));
    }

    #[test]
    fn test_select_prodj_interface_never_picks_wifi_in_auto() {
        let ifaces = vec![ProDjInterface {
            name: "wlan0".to_string(),
            ip: Ipv4Addr::new(192, 168, 85, 50),
            prefix_len: 24,
            broadcast: Ipv4Addr::new(192, 168, 85, 255),
            mac: [0x11; 6],
            is_wireless: true,
        }];
        assert!(
            select_prodj_interface(&ifaces, "auto", Some(Ipv4Addr::new(192, 168, 85, 17))).is_none()
        );
    }
}
