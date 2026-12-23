//! The sending side.

use crate::archive::{DvzipWriter, Manifest};
use crate::http::{Connection, Connector};
use crate::proto::{self, AskRequest, FileInfo, Identity};
use crate::{Error, Found, Result, mdns};
use flate2::{Compression, write::GzEncoder};
use std::io::{self, BufWriter, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;

const DISCOVER_TIMEOUT: Duration = Duration::from_secs(10);
/// A person has to answer on the other device.
const ASK_TIMEOUT: Duration = Duration::from_secs(90);
const UPLOAD_REPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// A receiver that has told us its name, and can therefore be sent to.
#[derive(Clone, Debug, PartialEq)]
pub struct Peer {
    pub id: String,
    pub name: String,
    pub addr: SocketAddr,
    pub flags: u16,
}

#[derive(Clone, Debug)]
pub enum Payload {
    Files(Vec<PathBuf>),
    Link(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SendProgress {
    /// Waiting for someone to accept on the other device.
    Waiting,
    Sending {
        sent: u64,
        total: u64,
    },
}

/// Asks a receiver for its name. `None` means that it is there but does not want to be visible
/// to us, because it only accepts contacts.
pub async fn discover(found: &Found) -> Result<Option<Peer>> {
    let mut connection = Connector::new()?.connect(found.addr).await?;
    let body = proto::discover_request()?;
    let response = connection.post("/Discover", "close", &body, DISCOVER_TIMEOUT).await?;
    if response.status != 200 {
        return Ok(None);
    }
    let name = proto::receiver_name(&response.body)?;
    Ok(name.map(|name| Peer { id: found.id.clone(), name, addr: found.addr, flags: found.flags }))
}

/// Offers `payload` to `peer` and sends it if accepted. Dropping the future cancels.
pub async fn send(
    me: &Identity,
    peer: &Peer,
    payload: Payload,
    progress: mpsc::UnboundedSender<SendProgress>,
) -> Result<()> {
    let mut ask = AskRequest { sender: me.name.clone(), ..Default::default() };
    let manifest = match payload {
        Payload::Link(link) => {
            ask.links.push(link);
            None
        }
        Payload::Files(paths) => {
            let manifest = tokio::task::spawn_blocking(move || Manifest::scan(&paths))
                .await
                .map_err(io::Error::other)??;
            let files = manifest.top_level.iter();
            ask.files = files
                .map(|t| FileInfo { name: t.name.clone(), is_dir: t.is_dir, size: Some(t.size) })
                .collect();
            Some(manifest)
        }
    };

    // Not the connection used for `/Discover`: iOS ignores requests on that one.
    let mut connection = Connector::new()?.connect(peer.addr).await?;
    let _ = progress.send(SendProgress::Waiting);
    let transfer_id = random_uuid();
    let body = proto::ask_request(me, &transfer_id, &ask)?;
    let response = connection.post("/Ask", "keep-alive", &body, ASK_TIMEOUT).await?;
    if response.status != 200 {
        return Err(Error::Declined);
    }
    match manifest {
        // `/Upload` has to use the connection on which `/Ask` was accepted.
        Some(manifest) => upload(connection, peer, &transfer_id, manifest, progress).await,
        None => Ok(()),
    }
}

async fn upload(
    mut connection: Connection,
    peer: &Peer,
    transfer_id: &str,
    manifest: Manifest,
    progress: mpsc::UnboundedSender<SendProgress>,
) -> Result<()> {
    let dvzip = peer.flags & mdns::FLAG_DVZIP != 0;
    let content_type = if dvzip { "application/x-dvzip" } else { "application/x-cpio" };
    let size = manifest.archive_size().to_string();
    let headers = [
        ("User-Agent", "AirDrop/1.0"),
        ("TotalBytes", &size),
        ("Content-Type", content_type),
        ("TransferID", transfer_id),
        ("Connection", "keep-alive"),
        ("Transfer-Encoding", "chunked"),
    ];
    connection.write_head("/Upload", &headers).await?;

    let (tx, mut rx) = mpsc::channel(8);
    let packing = tokio::task::spawn_blocking(move || pack(&manifest, dvzip, tx, progress));
    let sending = async {
        while let Some(chunk) = rx.recv().await {
            connection.write_chunk(&chunk).await?;
        }
        Ok::<_, Error>(())
    };
    let sent = sending.await;
    // Lets the packing thread stop if sending failed.
    drop(rx);
    let packed = packing.await.map_err(io::Error::other)?;
    if let Err(e) = sent {
        // The receiver may have explained itself before it stopped reading.
        return match connection.read_response(Duration::from_secs(2)).await {
            Ok(response) => check(response.status),
            Err(_) => Err(e),
        };
    }
    // If packing failed, return without the final chunk so that the receiver sees a broken
    // transfer rather than a complete one.
    packed?;
    connection.write_chunk(&[]).await?;
    check(connection.read_response(UPLOAD_REPLY_TIMEOUT).await?.status)
}

fn check(status: u16) -> Result<()> {
    if status == 200 { Ok(()) } else { Err(Error::Refused(status)) }
}

fn pack(
    manifest: &Manifest,
    dvzip: bool,
    tx: mpsc::Sender<Vec<u8>>,
    progress: mpsc::UnboundedSender<SendProgress>,
) -> io::Result<()> {
    let out = BufWriter::with_capacity(64 * 1024, ChannelWriter(tx));
    let total = manifest.content_size;
    let mut sent = 0;
    let on_bytes = |n| {
        sent += n;
        let _ = progress.send(SendProgress::Sending { sent, total });
    };
    let mut out = if dvzip {
        let mut w = DvzipWriter::new(out);
        manifest.write(&mut w, on_bytes)?;
        w.finish()?
    } else {
        let mut w = GzEncoder::new(out, Compression::fast());
        manifest.write(&mut w, on_bytes)?;
        w.finish()?
    };
    out.flush()
}

struct ChannelWriter(mpsc::Sender<Vec<u8>>);

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let sent = self.0.blocking_send(buf.to_vec());
        sent.map(|()| buf.len()).map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A version 4 UUID in upper case, as Apple writes them.
fn random_uuid() -> String {
    let n = rand::random::<u128>() & !(0xf << 76) & !(0xc << 60) | 4 << 76 | 8 << 60;
    let hex = format!("{n:032X}");
    [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-")
}

#[cfg(test)]
mod tests {
    #[test]
    fn uuid_has_version_and_variant() {
        let id = super::random_uuid();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!("89AB".contains(&id[19..20]));
    }
}
