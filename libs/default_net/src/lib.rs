//! The MAC address of the network interface this computer reaches the others through: the one of the default route.

use std::path::Path;

pub struct Mac {
    /// `AA:BB:CC:DD:EE:FF`
    pub addr: String,
}

/// None when there is no default route, or its interface has no address of its own (a VPN); on other systems always (the
/// caller then asks the `mac_address` crate).
pub fn get_mac() -> Option<Mac> {
    mac_in(Path::new("/proc/net"), Path::new("/sys/class/net"))
}

fn mac_in(proc_net: &Path, class_net: &Path) -> Option<Mac> {
    let read = |name: &str| std::fs::read_to_string(proc_net.join(name)).unwrap_or_default();
    let interface = default_v4(&read("route")).or_else(|| default_v6(&read("ipv6_route")))?;
    let addr = std::fs::read_to_string(class_net.join(interface).join("address"))
        .ok()?
        .trim()
        .to_uppercase();
    let parts: Vec<&str> = addr.split(':').collect();
    let is_mac = parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()));
    (is_mac && addr != "00:00:00:00:00:00").then_some(Mac { addr })
}

const UP: u32 = 1;
const REJECT: u32 = 0x200;

fn usable(flags: &str) -> bool {
    u32::from_str_radix(flags, 16).is_ok_and(|f| f & UP != 0 && f & REJECT == 0)
}

/// /proc/net/route: Iface Destination Gateway Flags RefCnt Use Metric Mask … (in hexadecimal, but for the metric).
fn default_v4(table: &str) -> Option<String> {
    let routes = table.lines().skip(1).filter_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 8 || f[1] != "00000000" || f[7] != "00000000" || !usable(f[3]) {
            return None;
        }
        Some((f[6].parse::<u32>().ok()?, f[0].to_string()))
    });
    routes
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, name)| name)
}

/// /proc/net/ipv6_route: destination, its length, source, its length, next hop, metric, references, use, flags, device
/// (no header, everything in hexadecimal).
fn default_v6(table: &str) -> Option<String> {
    let routes = table.lines().filter_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() != 10
            || f[0].bytes().any(|b| b != b'0')
            || f[1] != "00"
            || f[9] == "lo"
            || !usable(f[8])
        {
            return None;
        }
        Some((u32::from_str_radix(f[5], 16).ok()?, f[9].to_string()))
    });
    routes
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, name)| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const V4: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
        wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
        eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
        down0\t00000000\t0101A8C0\t0002\t0\t0\t1\t00000000\t0\t0\t0\n\
        tun0\t00000000\t00000000\t0001\t0\t0\t5\t00000080\t0\t0\t0\n\
        eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
    const V6: &str = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 wlan0\n\
        00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000064 00000001 00000000 00000003 eth1\n\
        00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 00000001 00000001 00000000 00200200 lo\n\
        fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 eth0\n";

    #[test]
    fn the_default_route_with_the_lowest_metric_wins() {
        assert_eq!(default_v4(V4).as_deref(), Some("eth0"));
        assert_eq!(default_v6(V6).as_deref(), Some("eth1"));
        for none in [
            "",
            "Iface\tDestination\n",
            "nonsense\n\n\tx",
            V4.lines().next().unwrap(),
        ] {
            assert!(
                default_v4(none).is_none() && default_v6(none).is_none(),
                "{none:?}"
            );
        }
    }

    #[test]
    fn the_address_is_the_one_of_that_interface() {
        let dir = std::env::temp_dir().join(format!("default-net-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |f: &str, t: &str| {
            let f = dir.join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, t).unwrap();
        };
        let mac = || mac_in(&dir.join("net"), &dir.join("class")).map(|m| m.addr);
        assert!(mac().is_none(), "nothing there");
        write("net/ipv6_route", V6);
        write("class/eth1/address", "02:00:00:00:00:0b\n");
        write("class/eth0/address", "02:00:00:00:00:0a\n");
        assert_eq!(mac().as_deref(), Some("02:00:00:00:00:0B"), "only IPv6");
        write("net/route", V4);
        assert_eq!(mac().as_deref(), Some("02:00:00:00:00:0A"));
        for odd in [
            "00:00:00:00:00:00\n",
            "\n",
            "02:00:00:00:00:0a:0b\n",
            "zz:00:00:00:00:0a\n",
        ] {
            write("class/eth0/address", odd);
            assert!(mac().is_none(), "{odd:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
