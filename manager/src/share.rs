//! Sharing the engine's API on the network: where the engine listens, the stable API key, and the addresses to
//! reach it at.
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use basalt_common::util::{random_token, read_private_text, write_private};
use serde::Serialize;

use crate::settings::{Paths, Settings};

/// Where `basalt serve` listens and whether it is started with the key file.
#[derive(Debug, Clone, PartialEq)]
pub struct Binding {
    pub host: String,
    pub port: u16,
    /// The settings key that names `port`, for the "port is taken" message.
    pub setting: &'static str,
    /// The key the engine requires; none when the engine is started without `--api-key-file`.
    pub key_file: Option<PathBuf>,
}

/// Loopback on `engine_port` with the key, or 0.0.0.0 on `share_port` with the key unless `share_key` is off.
pub fn binding(paths: &Paths, s: &Settings) -> Binding {
    if s.share_api {
        Binding {
            host: "0.0.0.0".into(),
            port: s.share_port,
            setting: "share_port",
            key_file: s.share_key.then(|| paths.engine_key()),
        }
    } else {
        Binding {
            host: "127.0.0.1".into(),
            port: s.engine_port,
            setting: "engine_port",
            key_file: Some(paths.engine_key()),
        }
    }
}

/// The engine key, made once on first use and kept across Manager restarts.
pub fn read_or_create_key(path: &std::path::Path) -> Result<String, String> {
    match read_private_text(path) {
        Ok(t) if !t.trim().is_empty() => Ok(t.trim().to_string()),
        Ok(_) => new_key(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => new_key(path),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Replace the engine key with a new one.
pub fn new_key(path: &std::path::Path) -> Result<String, String> {
    let k = random_token();
    write_private(path, k.as_bytes())?;
    Ok(k)
}

/// The share_port a PATCH may set: a port above the system ones.
pub fn check_port(port: u16, s: &Settings) -> Result<(), String> {
    if port < 1024 {
        return Err("the port must be between 1024 and 65535".into());
    }
    if port == s.port {
        return Err(format!("port {port} is the Manager's own port"));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Lan,
    Tailscale,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Address {
    pub address: Ipv4Addr,
    pub kind: Kind,
    pub interface: String,
}

fn virtual_interface(name: &str) -> bool {
    ["docker", "br-", "virbr", "veth", "cni", "flannel", "cali", "lxc", "lxd", "podman"]
        .iter()
        .any(|p| name.starts_with(p))
}

fn tailnet(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

/// The private IPv4 addresses worth sharing: the primary LAN address first, other LAN addresses next, Tailscale
/// last. Loopback, link-local, public addresses, container bridges and VM networks are left out.
pub fn filter(ifaces: &[(String, Ipv4Addr)], primary: Option<Ipv4Addr>) -> Vec<Address> {
    let mut v: Vec<Address> = ifaces
        .iter()
        .filter(|(name, ip)| {
            !virtual_interface(name)
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !(ip.octets()[0] == 172 && ip.octets()[1] == 17)
                && (ip.is_private() || tailnet(*ip))
        })
        .map(|(name, ip)| Address {
            address: *ip,
            kind: if tailnet(*ip) { Kind::Tailscale } else { Kind::Lan },
            interface: name.clone(),
        })
        .collect();
    v.sort_by_key(|a| (a.kind == Kind::Tailscale, Some(a.address) != primary));
    v
}

/// The address this machine sends to the internet from: what the OS routes through its default gateway. Opening a UDP
/// socket sends nothing.
fn primary_address() -> Option<Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    }
}

/// This machine's shareable addresses now.
pub fn addresses() -> Vec<Address> {
    let ifaces: Vec<(String, Ipv4Addr)> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) => Some((i.name, v4)),
            IpAddr::V6(_) => None,
        })
        .collect();
    filter(&ifaces, primary_address())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn the_engine_listens_where_the_settings_say() {
        let paths = Paths::new("/d".into());
        let mut s = Settings::default();
        let b = binding(&paths, &s);
        assert_eq!((b.host.as_str(), b.port, b.setting), ("127.0.0.1", 18080, "engine_port"));
        assert_eq!(b.key_file, Some(paths.engine_key()));
        s.share_api = true;
        s.share_port = 18391;
        let b = binding(&paths, &s);
        assert_eq!((b.host.as_str(), b.port, b.setting), ("0.0.0.0", 18391, "share_port"));
        assert_eq!(b.key_file, Some(paths.engine_key()));
        s.share_key = false;
        assert_eq!(binding(&paths, &s).key_file, None);
        // a loopback engine always has its key
        s.share_api = false;
        assert_eq!(binding(&paths, &s).key_file, Some(paths.engine_key()));
    }

    #[test]
    fn the_key_is_kept_until_it_is_regenerated() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("engine.key");
        let a = read_or_create_key(&p).unwrap();
        assert_eq!(a.len(), 64);
        assert_eq!(read_or_create_key(&p).unwrap(), a);
        let b = new_key(&p).unwrap();
        assert_ne!(a, b);
        assert_eq!(read_or_create_key(&p).unwrap(), b);
    }

    #[test]
    fn only_private_non_virtual_addresses_are_listed_primary_first() {
        let list: Vec<(String, Ipv4Addr)> = [
            ("lo", "127.0.0.1"),
            ("docker0", "172.17.0.1"),
            ("br-1a2b3c", "172.18.0.1"),
            ("virbr0", "192.168.50.1"),
            ("eth9", "172.17.5.5"),
            ("enp5s0", "10.0.0.7"),
            ("tailscale0", "100.101.102.103"),
            ("wlp3s0", "192.168.1.40"),
            ("wlan1", "169.254.3.4"),
            ("wan0", "8.8.4.4"),
            ("cgnat", "100.10.0.1"),
        ]
        .iter()
        .map(|(n, a)| (n.to_string(), ip(a)))
        .collect();
        let got = filter(&list, Some(ip("192.168.1.40")));
        let addrs: Vec<String> = got.iter().map(|a| a.address.to_string()).collect();
        assert_eq!(addrs, ["192.168.1.40", "10.0.0.7", "100.101.102.103"]);
        assert_eq!(got[2].kind, Kind::Tailscale);
        assert_eq!(got[0].interface, "wlp3s0");
        // without a known primary the interface order stays
        assert_eq!(filter(&list, None)[0].address, ip("10.0.0.7"));
    }

    #[test]
    fn the_port_is_checked() {
        let s = Settings::default();
        assert!(check_port(1023, &s).is_err());
        assert!(check_port(7443, &s).unwrap_err().contains("Manager"));
        assert!(check_port(8080, &s).is_ok());
    }
}
