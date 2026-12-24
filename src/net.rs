use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInterface {
    pub name: String,
    pub ip: IpAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedPrivateNet {
    pub bind_addr: SocketAddr,
    pub display_ip: IpAddr,
}

pub fn resolve_private_network(
    host: Option<IpAddr>,
    interface: Option<&str>,
    port: u16,
) -> Result<ResolvedPrivateNet, String> {
    if let Some(ip) = host {
        let display_ip = if ip.is_unspecified() {
            auto_detect_lan_ip()
                .map(IpAddr::V4)
                .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
        } else {
            ip
        };
        return Ok(ResolvedPrivateNet {
            bind_addr: SocketAddr::new(ip, port),
            display_ip,
        });
    }

    let interfaces = list_interfaces()?;

    if let Some(target_name) = interface {
        let matched = find_interface_ip(&interfaces, target_name).ok_or_else(|| {
            let available = interfaces
                .iter()
                .map(|i| format!("{} ({})", i.name, i.ip))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "지정한 인터페이스 '{target_name}'을(를) 찾을 수 없습니다. 사용 가능: {available}"
            )
        })?;
        return Ok(ResolvedPrivateNet {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], port)),
            display_ip: matched,
        });
    }

    let route_probe = probe_default_route_ipv4();
    let best_ip = select_best_lan_ip(&interfaces, route_probe).ok_or_else(|| {
        "사용 가능한 LAN IPv4 주소를 자동으로 찾지 못했습니다. --host <IP> 또는 --interface <NAME> 옵션을 지정해 주세요."
            .to_string()
    })?;

    Ok(ResolvedPrivateNet {
        bind_addr: SocketAddr::from(([0, 0, 0, 0], port)),
        display_ip: IpAddr::V4(best_ip),
    })
}

pub fn format_host_for_url(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

fn auto_detect_lan_ip() -> Option<Ipv4Addr> {
    let interfaces = list_interfaces().ok()?;
    let route_probe = probe_default_route_ipv4();
    select_best_lan_ip(&interfaces, route_probe)
}

fn list_interfaces() -> Result<Vec<NetworkInterface>, String> {
    let raw = local_ip_address::list_afinet_netifas()
        .map_err(|err| format!("네트워크 인터페이스 목록을 조회하지 못했습니다: {err}"))?;
    Ok(raw
        .into_iter()
        .map(|(name, ip)| NetworkInterface { name, ip })
        .collect())
}

fn find_interface_ip(interfaces: &[NetworkInterface], target_name: &str) -> Option<IpAddr> {
    let exact: Vec<&NetworkInterface> = interfaces
        .iter()
        .filter(|i| i.name == target_name)
        .collect();
    let candidates: Vec<&NetworkInterface> = if exact.is_empty() {
        interfaces
            .iter()
            .filter(|i| i.name.eq_ignore_ascii_case(target_name))
            .collect()
    } else {
        exact
    };

    candidates
        .iter()
        .find(|i| matches!(i.ip, IpAddr::V4(v4) if is_usable_ipv4(v4)))
        .or_else(|| candidates.iter().find(|i| matches!(i.ip, IpAddr::V4(_))))
        .or_else(|| candidates.iter().find(|i| !i.ip.is_loopback()))
        .map(|i| i.ip)
}

fn probe_default_route_ipv4() -> Option<Ipv4Addr> {
    for target in ["1.1.1.1:80", "8.8.8.8:80"] {
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if socket.connect(target).is_err() {
            continue;
        }
        if let Ok(SocketAddr::V4(local)) = socket.local_addr() {
            let ip = *local.ip();
            if is_usable_ipv4(ip) {
                return Some(ip);
            }
        }
    }
    None
}

pub fn select_best_lan_ip(
    interfaces: &[NetworkInterface],
    route_probe_ip: Option<Ipv4Addr>,
) -> Option<Ipv4Addr> {
    if let Some(probe) = route_probe_ip.filter(|ip| is_usable_ipv4(*ip)) {
        let attached_iface = interfaces
            .iter()
            .find(|i| i.ip == IpAddr::V4(probe));
        if let Some(iface) = attached_iface {
            if !is_virtual_or_vpn_interface(&iface.name) && !is_likely_virtual_ip(probe) {
                return Some(probe);
            }
        }
    }

    let best = interfaces
        .iter()
        .filter_map(|iface| match iface.ip {
            IpAddr::V4(ip) if is_usable_ipv4(ip) => {
                let mut score: i32 = 0;
                if !is_virtual_or_vpn_interface(&iface.name) {
                    score += 100;
                }
                if ip.is_private() {
                    score += 50;
                    let octets = ip.octets();
                    if octets[0] == 192 && octets[1] == 168 {
                        score += 20;
                    } else if octets[0] == 10 {
                        score += 15;
                    } else if octets[0] == 172 && (16..=31).contains(&octets[1]) {
                        score += 10;
                    }
                }
                if !is_likely_virtual_ip(ip) {
                    score += 25;
                }
                if route_probe_ip == Some(ip) {
                    score += 30;
                }
                Some((score, ip))
            }
            _ => None,
        })
        .max_by_key(|(score, _)| *score)
        .map(|(_, ip)| ip);

    best.or_else(|| route_probe_ip.filter(|ip| is_usable_ipv4(*ip)))
}

fn is_usable_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
}

fn is_likely_virtual_ip(ip: Ipv4Addr) -> bool {
    matches!(
        ip.octets(),
        // VirtualBox Host-Only default
        [192, 168, 56, 1]
        // Docker default bridge
        | [172, 17, 0, 1]
    )
}

fn is_virtual_or_vpn_interface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const SUBSTRINGS: &[&str] = &[
        "vmware",
        "vmnet",
        "vethernet",
        "wsl",
        "hyper-v",
        "default switch",
        "docker",
        "br-",
        "veth",
        "virbr",
        "vbox",
        "virtualbox",
        "virtual",
        "host-only",
        "loopback",
        "awdl",
        "llw",
        "anpi",
        "bridge",
        "tailscale",
        "zerotier",
        "wireguard",
        "vpn",
        "hamachi",
        "radmin",
        "nordlynx",
        "cloudflarewarp",
        "warp",
    ];
    if SUBSTRINGS.iter().any(|needle| lower.contains(needle)) {
        return true;
    }

    const INDEXED_PREFIXES: &[&str] = &["lo", "tun", "utun", "tap", "wg", "ppp"];
    INDEXED_PREFIXES.iter().any(|prefix| {
        if let Some(rest) = lower.strip_prefix(prefix) {
            rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit())
        } else {
            false
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ip: &str) -> NetworkInterface {
        NetworkInterface {
            name: name.to_string(),
            ip: ip.parse().unwrap(),
        }
    }

    #[test]
    fn picks_physical_lan_over_windows_virtual_adapters() {
        let interfaces = vec![
            iface("VMware Network Adapter VMnet8", "192.168.113.1"),
            iface("VMware Network Adapter VMnet1", "192.168.54.1"),
            iface("이더넷 2", "192.168.56.1"),
            iface("vEthernet (WSL (Hyper-V firewall))", "172.17.32.1"),
            iface("vEthernet (Default Switch)", "172.29.0.1"),
            iface("이더넷", "192.168.219.108"),
        ];

        assert_eq!(
            select_best_lan_ip(&interfaces, Some("192.168.219.108".parse().unwrap())),
            Some("192.168.219.108".parse().unwrap())
        );
        assert_eq!(
            select_best_lan_ip(&interfaces, None),
            Some("192.168.219.108".parse().unwrap())
        );
    }

    #[test]
    fn deprioritizes_vpn_route_probe_for_physical_lan() {
        let interfaces = vec![
            iface("utun0", "10.8.0.2"),
            iface("Tailscale", "100.64.10.2"),
            iface("Wi-Fi", "192.168.0.42"),
        ];

        assert_eq!(
            select_best_lan_ip(&interfaces, Some("10.8.0.2".parse().unwrap())),
            Some("192.168.0.42".parse().unwrap())
        );
    }

    #[test]
    fn excludes_loopback_and_link_local() {
        let interfaces = vec![
            iface("lo", "127.0.0.1"),
            iface("eth0", "169.254.12.34"),
            iface("eth1", "0.0.0.0"),
        ];

        assert_eq!(select_best_lan_ip(&interfaces, None), None);
    }

    #[test]
    fn formats_ipv4_and_ipv6_for_url() {
        assert_eq!(
            format_host_for_url("192.168.0.5".parse().unwrap()),
            "192.168.0.5"
        );
        assert_eq!(format_host_for_url("::1".parse().unwrap()), "[::1]");
    }
}
