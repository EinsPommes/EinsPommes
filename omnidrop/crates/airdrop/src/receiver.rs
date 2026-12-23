//! The receiving side: an HTTPS server that answers `/Discover`, `/Ask` and `/Upload`.

use crate::proto::{self, FileInfo, Identity};
use crate::{Result, archive, names, tls};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::time::{sleep, timeout};
use tokio_rustls::{TlsAcceptor, rustls::ServerConfig};

/// `/Ask` can carry a preview image and the sender's certificates, but not much more.
const MAX_PLIST: usize = 16 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Senders give up after about 45 seconds.
const ASK_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Debug)]
pub enum ReceiverEvent {
    /// Someone wants to send something. It is declined unless `reply` receives an accept.
    Ask(IncomingAsk),
    /// Bytes of file content received so far.
    Progress {
        id: u64,
        received: u64,
    },
    /// All files have arrived. For links this directly follows the accept, with no paths.
    Finished {
        id: u64,
        paths: Vec<PathBuf>,
    },
    Failed {
        id: u64,
        error: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    Accept,
    Decline,
}

#[derive(Debug)]
pub struct IncomingAsk {
    pub id: u64,
    /// The name the sender gave itself. Nothing proves that it is true.
    pub sender: String,
    pub files: Vec<FileInfo>,
    pub links: Vec<String>,
    /// Closed when the sender gives up or the question times out.
    pub reply: oneshot::Sender<Decision>,
}

struct Shared {
    identity: Identity,
    download_dir: PathBuf,
    events: mpsc::UnboundedSender<ReceiverEvent>,
    next_id: AtomicU64,
}

impl Shared {
    fn emit(&self, event: ReceiverEvent) {
        let _ = self.events.send(event);
    }
}

pub struct Receiver {
    shared: Arc<Shared>,
    tls: Arc<ServerConfig>,
}

/// An accepted transfer whose upload has not started. Lives as long as its connection, so
/// permission given to one sender cannot be used by another.
struct Accepted {
    id: u64,
    shared: Arc<Shared>,
    settled: bool,
}

impl Drop for Accepted {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let error = "the sender disconnected before sending anything".into();
        self.shared.emit(ReceiverEvent::Failed { id: self.id, error });
    }
}

type Slot = Arc<Mutex<Option<Accepted>>>;
type Reply = Response<Full<Bytes>>;

impl Receiver {
    pub fn new(
        identity: Identity,
        download_dir: PathBuf,
        events: mpsc::UnboundedSender<ReceiverEvent>,
    ) -> Result<Self> {
        let shared = Shared { identity, download_dir, events, next_id: AtomicU64::new(1) };
        Ok(Self { shared: Arc::new(shared), tls: tls::server_config()? })
    }

    /// Accepts connections until the future is dropped, which also ends running transfers.
    pub async fn serve(&self, listener: TcpListener) {
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let mut connections = tokio::task::JoinSet::new();
        loop {
            while connections.try_join_next().is_some() {}
            let permit = slots.clone().acquire_owned().await.expect("semaphore stays open");
            let tcp = match listener.accept().await {
                Ok((tcp, peer)) => {
                    tracing::debug!("connection from {peer}");
                    tcp
                }
                Err(e) => {
                    tracing::warn!("accepting a connection failed: {e}");
                    sleep(Duration::from_millis(500)).await;
                    continue;
                }
            };
            let (shared, tls) = (self.shared.clone(), self.tls.clone());
            connections.spawn(async move {
                if let Err(e) = serve_connection(shared, tls, tcp).await {
                    tracing::debug!("connection ended: {e}");
                }
                drop(permit);
            });
        }
    }
}

type AnyError = Box<dyn std::error::Error + Send + Sync>;

async fn serve_connection(
    shared: Arc<Shared>,
    tls: Arc<ServerConfig>,
    tcp: TcpStream,
) -> std::result::Result<(), AnyError> {
    tcp.set_nodelay(true)?;
    let stream = timeout(HANDSHAKE_TIMEOUT, TlsAcceptor::from(tls).accept(tcp)).await??;
    let accepted = Slot::default();
    let service = service_fn(|request| handle(shared.clone(), accepted.clone(), request));
    hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(IDLE_TIMEOUT)
        .title_case_headers(true)
        .serve_connection(TokioIo::new(stream), service)
        .await?;
    Ok(())
}

fn reply(status: StatusCode, body: Vec<u8>) -> Reply {
    let mut response = Response::new(Full::new(body.into()));
    if status == StatusCode::OK {
        let kind = header::HeaderValue::from_static("application/octet-stream");
        response.headers_mut().insert(header::CONTENT_TYPE, kind);
    } else {
        // The sender may be in the middle of a body that nobody will read.
        let close = header::HeaderValue::from_static("close");
        response.headers_mut().insert(header::CONNECTION, close);
    }
    *response.status_mut() = status;
    response
}

async fn handle(shared: Arc<Shared>, slot: Slot, request: Request<Incoming>) -> Result<Reply> {
    if request.method() != Method::POST {
        return Ok(reply(StatusCode::BAD_REQUEST, vec![]));
    }
    tracing::debug!("{} {:?}", request.uri(), request.headers());
    match request.uri().path() {
        "/Discover" => {
            // The content does not matter, but it has to be read before replying. Otherwise the
            // connection is closed, and some senders use it for `/Ask` too.
            if read_body(request).await.is_none() {
                return Ok(reply(StatusCode::BAD_REQUEST, vec![]));
            }
            Ok(reply(StatusCode::OK, proto::discover_response(&shared.identity)?))
        }
        "/Ask" => handle_ask(shared, slot, request).await,
        "/Upload" => Ok(handle_upload(shared, slot, request).await),
        _ => Ok(reply(StatusCode::BAD_REQUEST, vec![])),
    }
}

async fn read_body(request: Request<Incoming>) -> Option<Bytes> {
    let body = Limited::new(request.into_body(), MAX_PLIST).collect();
    Some(timeout(IDLE_TIMEOUT, body).await.ok()?.ok()?.to_bytes())
}

async fn handle_ask(shared: Arc<Shared>, slot: Slot, request: Request<Incoming>) -> Result<Reply> {
    let bad_request = Ok(reply(StatusCode::BAD_REQUEST, vec![]));
    let Some(body) = read_body(request).await else {
        return bad_request;
    };
    let ask = match proto::parse_ask(&body) {
        Ok(ask) => ask,
        Err(e) => {
            tracing::info!("ignoring an invalid request: {e}");
            return bad_request;
        }
    };
    let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
    let only_links = ask.files.is_empty();
    let (tx, rx) = oneshot::channel();
    shared.emit(ReceiverEvent::Ask(IncomingAsk {
        id,
        sender: ask.sender,
        files: ask.files,
        links: ask.links,
        reply: tx,
    }));
    if !matches!(timeout(ASK_TIMEOUT, rx).await, Ok(Ok(Decision::Accept))) {
        return Ok(reply(StatusCode::NOT_ACCEPTABLE, vec![]));
    }
    if only_links {
        // The links were in the request itself; no upload follows.
        shared.emit(ReceiverEvent::Finished { id, paths: vec![] });
    } else {
        let accepted = Accepted { id, shared: shared.clone(), settled: false };
        *slot.lock().expect("not poisoned") = Some(accepted);
    }
    Ok(reply(StatusCode::OK, proto::ask_response(&shared.identity)?))
}

async fn handle_upload(shared: Arc<Shared>, slot: Slot, request: Request<Incoming>) -> Reply {
    let Some(mut accepted) = slot.lock().expect("not poisoned").take() else {
        tracing::info!("refusing an upload that was not accepted");
        return reply(StatusCode::FORBIDDEN, vec![]);
    };
    let id = accepted.id;
    // From here on this function reports the outcome, unless the connection breaks and its
    // future is dropped. `accepted` then reports the failure.
    let result = receive_upload(&shared, id, request.into_body()).await;
    accepted.settled = true;
    match result {
        Ok(paths) => {
            shared.emit(ReceiverEvent::Finished { id, paths });
            let mut response = reply(StatusCode::OK, vec![]);
            let close = header::HeaderValue::from_static("close");
            response.headers_mut().insert(header::CONNECTION, close);
            response
        }
        Err(e) => {
            shared.emit(ReceiverEvent::Failed { id, error: e.to_string() });
            reply(StatusCode::INTERNAL_SERVER_ERROR, vec![])
        }
    }
}

async fn receive_upload(
    shared: &Arc<Shared>,
    id: u64,
    mut body: Incoming,
) -> io::Result<Vec<PathBuf>> {
    let (tx, rx) = mpsc::channel::<Bytes>(16);
    let mut unpacking = tokio::task::spawn_blocking({
        let shared = shared.clone();
        move || unpack_and_move(&shared, id, ChannelReader { rx, current: Bytes::new() })
    });
    let feed = async {
        loop {
            match timeout(IDLE_TIMEOUT, body.frame()).await {
                Err(_) => return Err(io::Error::from(io::ErrorKind::TimedOut)),
                Ok(None) => return Ok(()),
                Ok(Some(Err(e))) => return Err(io::Error::other(e)),
                Ok(Some(Ok(frame))) => {
                    let data = frame.into_data().unwrap_or_default();
                    if tx.send(data).await.is_err() {
                        // Unpacking is done, or has failed.
                        return Ok(());
                    }
                }
            }
        }
    };
    let joined = tokio::select! {
        done = &mut unpacking => done,
        fed = feed => {
            // Closing the channel makes the reader see the end of the body.
            drop(tx);
            let unpacked = unpacking.await;
            if let (Err(e), Ok(Err(_))) = (fed, &unpacked) {
                return Err(e);
            }
            unpacked
        }
    };
    let paths = joined.map_err(io::Error::other)??;
    // Read what is left, normally just the final chunk. Closing the connection with unread data
    // could destroy the reply before the sender sees it.
    let drain = async { while let Some(Ok(_)) = body.frame().await {} };
    let _ = timeout(Duration::from_secs(1), drain).await;
    Ok(paths)
}

fn unpack_and_move(shared: &Shared, id: u64, body: ChannelReader) -> io::Result<Vec<PathBuf>> {
    let dir = &shared.download_dir;
    std::fs::create_dir_all(dir)?;
    // Unpack next to the final location, so that unfinished files are never mistaken for
    // finished ones. The folder is deleted when `staging` is dropped.
    let staging = tempfile::Builder::new().prefix(".omnidrop-").tempdir_in(dir)?;
    let mut received = 0;
    archive::unpack(body, staging.path(), |n| {
        received += n;
        shared.emit(ReceiverEvent::Progress { id, received });
    })?;
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(staging.path())? {
        let entry = entry?;
        let target = names::unused_path(dir, Path::new(&entry.file_name()));
        std::fs::rename(entry.path(), &target)?;
        paths.push(target);
    }
    if paths.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the upload contained no files"));
    }
    paths.sort();
    Ok(paths)
}

/// Reads body chunks that arrive over a channel. For use on a blocking thread.
struct ChannelReader {
    rx: mpsc::Receiver<Bytes>,
    current: Bytes,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            match self.rx.blocking_recv() {
                Some(next) => self.current = next,
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current.split_to(n));
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Connector;

    const WAIT: Duration = Duration::from_secs(5);

    async fn start() -> (std::net::SocketAddr, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _) = mpsc::unbounded_channel();
        let receiver = Receiver::new(Identity::new("R"), dir.path().into(), tx).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { receiver.serve(listener).await });
        (addr, dir)
    }

    #[tokio::test]
    async fn connection_survives_a_slow_chunked_discover() {
        let (addr, _dir) = start().await;
        let mut connection = Connector::new().unwrap().connect(addr).await.unwrap();
        for _ in 0..2 {
            let headers = [("Transfer-Encoding", "chunked")];
            connection.write_head("/Discover", &headers).await.unwrap();
            sleep(Duration::from_millis(100)).await;
            connection.write_chunk(&proto::discover_request().unwrap()).await.unwrap();
            connection.write_chunk(&[]).await.unwrap();
            let response = connection.read_response(WAIT).await.unwrap();
            assert_eq!(proto::receiver_name(&response.body).unwrap().as_deref(), Some("R"));
        }
    }

    #[tokio::test]
    async fn uploads_need_an_accepted_question() {
        let (addr, dir) = start().await;
        let mut connection = Connector::new().unwrap().connect(addr).await.unwrap();
        let response = connection.post("/Upload", "close", b"070707", WAIT).await.unwrap();
        assert_eq!(response.status, 403);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
