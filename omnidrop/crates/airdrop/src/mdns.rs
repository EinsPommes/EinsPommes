//! Announcing and finding AirDrop receivers with multicast DNS on the AWDL link.
//!
//! This is not a general mDNS implementation. AWDL loses many packets and iOS looks for
//! receivers only briefly, so announcements and queries are repeated every few seconds, much
//! more often than ordinary mDNS responders do it.

use crate::{Link, Result};
use simple_dns::{
    CLASS, Name, Packet, PacketFlag, QTYPE, Question, ResourceRecord, TYPE,
    rdata::{AAAA, PTR, RData, SRV, TXT},
};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{Ipv6Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::time::Duration;
use tokio::{net::UdpSocket, sync::mpsc, task::JoinHandle, time::interval};

const SERVICE: &str = "_airdrop._tcp.local";
const GROUP: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
const PORT: u16 = 5353;
const TTL: u32 = 120;
const ANNOUNCE_EVERY: Duration = Duration::from_secs(2);
const QUERY_EVERY: Duration = Duration::from_millis(1500);

/// SupportsURL, SupportsMixedTypes and SupportsDiscover. Senders ignore receivers without
/// mixed types.
const FLAGS: u16 = 0x01 | 0x08 | 0x80;
/// Set by receivers that decode dvzip.
pub const FLAG_DVZIP: u16 = 0x02;

fn open(link: &Link) -> std::io::Result<Arc<UdpSocket>> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_only_v6(true)?;
    // Another responder, usually Avahi, normally holds the port as well.
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, PORT)).into())?;
    socket.set_multicast_if_v6(link.index)?;
    socket.set_multicast_hops_v6(255)?;
    socket.join_multicast_v6(&GROUP, link.index)?;
    socket.set_nonblocking(true)?;
    Ok(Arc::new(UdpSocket::from_std(StdUdpSocket::from(socket))?))
}

/// Receives a packet from `link`, ignoring those that arrive on other interfaces.
async fn receive(
    socket: &UdpSocket,
    link: &Link,
    buf: &mut [u8],
) -> std::io::Result<(usize, Ipv6Addr)> {
    loop {
        if let (n, SocketAddr::V6(from)) = socket.recv_from(buf).await?
            && from.scope_id() == link.index
        {
            return Ok((n, *from.ip()));
        }
    }
}

/// Sends to everyone on the link. AWDL drops off for moments at a time, so failures are only
/// logged; the next round tries again.
async fn multicast(socket: &UdpSocket, link: &Link, packet: &[u8]) {
    if let Err(e) = socket.send_to(packet, link.scoped(GROUP, PORT)).await {
        tracing::debug!("mDNS send failed: {e}");
    }
}

// ---- announcing ----

fn announcement(id: &str, addr: Ipv6Addr, port: u16, ttl: u32) -> Result<Vec<u8>> {
    let instance = format!("{id}.{SERVICE}");
    let host = format!("{id}.local");
    let flags = format!("flags={FLAGS}");
    let (service, instance, host) = (Name::new(SERVICE)?, Name::new(&instance)?, Name::new(&host)?);
    let record =
        |name: &Name, data| ResourceRecord::new(name.clone().into_owned(), CLASS::IN, ttl, data);

    let mut packet = Packet::new_reply(0);
    packet.set_flags(PacketFlag::AUTHORITATIVE_ANSWER);
    let srv = SRV { priority: 0, weight: 0, port, target: host.clone() };
    let txt = TXT::new().with_string(&flags)?;
    packet.answers = vec![
        record(&service, RData::PTR(PTR(instance.clone()))),
        record(&instance, RData::SRV(srv)).with_cache_flush(true),
        record(&instance, RData::TXT(txt)).with_cache_flush(true),
        record(&host, RData::AAAA(AAAA::from(addr))).with_cache_flush(true),
    ];
    Ok(packet.build_bytes_vec_compressed()?)
}

fn asks_about(raw: &[u8], id: &str) -> bool {
    let Ok(packet) = Packet::parse(raw) else { return false };
    let ours = [SERVICE.to_owned(), format!("{id}.{SERVICE}"), format!("{id}.local")];
    !packet.has_flags(PacketFlag::RESPONSE)
        && packet.questions.iter().any(|q| {
            let name = q.qname.to_string();
            ours.iter().any(|o| o.eq_ignore_ascii_case(&name))
        })
}

/// Makes this computer visible to nearby senders until dropped.
pub struct Advertiser {
    socket: Arc<UdpSocket>,
    goodbye: Vec<u8>,
    link: Link,
    task: JoinHandle<()>,
}

impl Advertiser {
    pub fn start(link: &Link, id: &str, port: u16) -> Result<Self> {
        let socket = open(link)?;
        let packet = announcement(id, link.addr, port, TTL)?;
        let goodbye = announcement(id, link.addr, port, 0)?;
        let task = tokio::spawn({
            let (socket, link, id) = (socket.clone(), link.clone(), id.to_owned());
            async move {
                let mut tick = interval(ANNOUNCE_EVERY);
                let mut buf = vec![0; 9000];
                loop {
                    tokio::select! {
                        _ = tick.tick() => multicast(&socket, &link, &packet).await,
                        got = receive(&socket, &link, &mut buf) => match got {
                            Ok((n, _)) if asks_about(&buf[..n], &id) => {
                                multicast(&socket, &link, &packet).await;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::debug!("mDNS receive failed: {e}");
                                tokio::time::sleep(Duration::from_secs(1)).await;
                            }
                        }
                    }
                }
            }
        });
        Ok(Self { socket, goodbye, link: link.clone(), task })
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        self.task.abort();
        // Without this, senders keep showing a device that is gone.
        let _ = self.socket.try_send_to(&self.goodbye, self.link.scoped(GROUP, PORT));
    }
}

// ---- browsing ----

/// A receiver seen on the link. Its name is not known until it answers `/Discover`.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub addr: SocketAddr,
    pub flags: u16,
}

fn query() -> Result<Vec<u8>> {
    let mut packet = Packet::new_query(0);
    let question =
        Question::new(Name::new(SERVICE)?, QTYPE::TYPE(TYPE::PTR), CLASS::IN.into(), false);
    packet.questions.push(question);
    Ok(packet.build_bytes_vec()?)
}

/// Extracts receivers from a reply. Records about one receiver normally share a packet, but any
/// that lack a port are skipped until a complete reply arrives.
fn parse_found(raw: &[u8], from: Ipv6Addr, link: &Link) -> Vec<Found> {
    let Ok(packet) = Packet::parse(raw) else { return Vec::new() };
    if !packet.has_flags(PacketFlag::RESPONSE) {
        return Vec::new();
    }
    let records = || packet.answers.iter().chain(&packet.additional_records);
    let suffix = format!(".{SERVICE}");
    records()
        .filter(|r| r.ttl > 0)
        .filter_map(|r| {
            let RData::SRV(srv) = &r.rdata else { return None };
            let id = r.name.to_string().strip_suffix(&suffix)?.to_owned();
            let addr = records().find_map(|a| match &a.rdata {
                RData::AAAA(ip) if a.name == srv.target => {
                    let ip = Ipv6Addr::from(ip.address);
                    ip.is_unicast_link_local().then_some(ip)
                }
                _ => None,
            });
            let flags = records().find_map(|t| match &t.rdata {
                RData::TXT(txt) if t.name == r.name => {
                    txt.attributes().get("flags")?.as_ref()?.parse().ok()
                }
                _ => None,
            });
            Some(Found {
                id,
                addr: link.scoped(addr.unwrap_or(from), srv.port),
                flags: flags.unwrap_or(0),
            })
        })
        .collect()
}

/// Reports receivers on `link` until `found` is closed. The same receiver is reported again
/// each time it answers.
pub async fn browse(link: Link, found: mpsc::UnboundedSender<Found>) -> Result<()> {
    let socket = open(&link)?;
    let query = query()?;
    let mut tick = interval(QUERY_EVERY);
    let mut buf = vec![0; 9000];
    loop {
        tokio::select! {
            _ = found.closed() => return Ok(()),
            _ = tick.tick() => multicast(&socket, &link, &query).await,
            got = receive(&socket, &link, &mut buf) => {
                let (n, from) = got?;
                for f in parse_found(&buf[..n], from, &link) {
                    let _ = found.send(f);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcement_is_understood() {
        let link = Link { name: "awdl0".into(), index: 3, addr: "fe80::1".parse().unwrap() };
        let raw = announcement("0123456789ab", link.addr, 8771, TTL).unwrap();
        let expected =
            Found { id: "0123456789ab".into(), addr: link.socket_addr(8771), flags: 137 };
        assert_eq!(parse_found(&raw, "fe80::9".parse().unwrap(), &link), [expected]);
        let goodbye = announcement("0123456789ab", link.addr, 8771, 0).unwrap();
        assert!(parse_found(&goodbye, link.addr, &link).is_empty());
        assert!(asks_about(&query().unwrap(), "0123456789ab"));
        assert!(!asks_about(&raw, "0123456789ab"), "replies are not questions");
        assert!(parse_found(b"junk", link.addr, &link).is_empty());
    }
}
