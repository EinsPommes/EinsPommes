//! AirDrop's application layer.
//!
//! AirDrop has two halves. The radio half, AWDL, is a peer-to-peer Wi-Fi link that appears to
//! the system as a network interface, usually `awdl0`. This crate does not implement it; a
//! separate daemon such as OWL has to provide that interface. This crate implements everything
//! above it: mDNS discovery, the Bluetooth advert that wakes nearby Apple devices, and the
//! `/Discover`, `/Ask` and `/Upload` requests over TLS.

mod archive;
mod ble;
mod http;
pub mod link;
mod mdns;
mod names;
mod proto;
mod receiver;
mod sender;
mod tls;

pub use ble::WakeAdvert;
pub use link::Link;
pub use mdns::{Advertiser, Found, browse};
pub use proto::{FileInfo, Identity};
pub use receiver::{Decision, IncomingAsk, Receiver, ReceiverEvent};
pub use sender::{Payload, Peer, SendProgress, discover, send};

/// The port receivers listen on. Senders learn it from mDNS, so another port also works.
pub const DEFAULT_PORT: u16 = 8771;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("malformed property list: {0}")]
    Plist(#[from] plist::Error),
    #[error("malformed mDNS packet: {0}")]
    Dns(#[from] simple_dns::SimpleDnsError),
    #[error("TLS setup failed: {0}")]
    Tls(String),
    #[error("Bluetooth: {0}")]
    Bluetooth(String),
    #[error("the other device sent an invalid reply: {0}")]
    Protocol(String),
    #[error("the other device declined")]
    Declined,
    #[error("the other device refused the upload (HTTP {0})")]
    Refused(u16),
    #[error("the other device stopped responding")]
    TimedOut,
    #[error("{0}")]
    Unsupported(String),
}

pub type Result<T> = std::result::Result<T, Error>;
