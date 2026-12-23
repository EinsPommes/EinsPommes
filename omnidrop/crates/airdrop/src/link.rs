//! Finding the network interface that the AWDL daemon provides.

use crate::{Error, Result};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};

pub const DEFAULT_INTERFACE: &str = "awdl0";

/// An interface with a link-local IPv6 address, which is all AirDrop uses.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub name: String,
    pub index: u32,
    pub addr: Ipv6Addr,
}

impl Link {
    /// Looks up an interface. Fails if it does not exist or has no usable address yet.
    #[cfg(target_os = "linux")]
    pub fn find(name: &str) -> Result<Self> {
        if !std::path::Path::new("/sys/class/net").join(name).exists() {
            return Err(Error::Unsupported(format!(
                "there is no {name} interface; an AWDL daemon such as OWL has to provide it"
            )));
        }
        let table = std::fs::read_to_string("/proc/net/if_inet6").unwrap_or_default();
        find_in(&table, name).ok_or_else(|| {
            Error::Unsupported(format!("{name} has no link-local IPv6 address (is it up?)"))
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn find(_name: &str) -> Result<Self> {
        Err(Error::Unsupported(
            "AirDrop needs an AWDL Wi-Fi link, and no driver provides one on this system".into(),
        ))
    }

    pub fn socket_addr(&self, port: u16) -> SocketAddr {
        SocketAddrV6::new(self.addr, port, 0, self.index).into()
    }

    /// Attaches this link's scope to a peer's address, without which it is not routable.
    pub fn scoped(&self, addr: Ipv6Addr, port: u16) -> SocketAddr {
        SocketAddrV6::new(addr, port, 0, self.index).into()
    }

    pub fn is_link_local(addr: &IpAddr) -> bool {
        matches!(addr, IpAddr::V6(a) if a.is_unicast_link_local())
    }
}

/// Parses `/proc/net/if_inet6`: address, index, prefix length, scope, flags, name.
#[cfg(any(target_os = "linux", test))]
fn find_in(table: &str, name: &str) -> Option<Link> {
    const TENTATIVE: u8 = 0x40;
    table.lines().find_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        let [addr, index, _, _, flags, iface] = fields[..] else {
            return None;
        };
        let addr = Ipv6Addr::from(u128::from_str_radix(addr, 16).ok()?);
        let flags = u8::from_str_radix(flags, 16).ok()?;
        (iface == name && addr.is_unicast_link_local() && flags & TENTATIVE == 0).then(|| Link {
            name: name.to_owned(),
            index: u32::from_str_radix(index, 16).unwrap_or(0),
            addr,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_interface_table() {
        let table = "\
00000000000000000000000000000001 01 80 10 80       lo
20010db8000000000000000000000001 0b 40 00 80    awdl0
fe80000000000000021122fffe334455 0b 40 20 80    awdl0
fe80000000000000021122fffe334456 0c 40 20 c0    awdl1
";
        let link = find_in(table, "awdl0").unwrap();
        assert_eq!(link.index, 11);
        assert_eq!(link.addr, "fe80::211:22ff:fe33:4455".parse::<Ipv6Addr>().unwrap());
        assert_eq!(find_in(table, "awdl1"), None, "address is still tentative");
        assert_eq!(find_in(table, "eth0"), None);
    }
}
