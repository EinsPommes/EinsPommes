//! Sender and receiver against each other over loopback.

use airdrop::*;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::timeout;

struct Rig {
    events: UnboundedReceiver<ReceiverEvent>,
    peer: Peer,
    me: Identity,
    dir: tempfile::TempDir,
}

const DVZIP: u16 = 2;

impl Rig {
    async fn new(flags: u16) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (tx, events) = mpsc::unbounded_channel();
        let inbox = dir.path().join("inbox");
        let receiver = Receiver::new(Identity::new("Receiver"), inbox, tx).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move { receiver.serve(listener).await });
        let peer = discover(&Found { id: "x".into(), addr, flags }).await.unwrap().unwrap();
        assert_eq!(peer.name, "Receiver");
        Self { events, peer, me: Identity::new("Sender"), dir }
    }

    fn file(&self, name: &str, data: &[u8]) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
        path
    }

    fn inbox(&self) -> PathBuf {
        self.dir.path().join("inbox")
    }

    fn send(&self, payload: Payload) -> tokio::task::JoinHandle<Result<()>> {
        let (me, peer) = (self.me.clone(), self.peer.clone());
        let (tx, _) = mpsc::unbounded_channel();
        tokio::spawn(async move { send(&me, &peer, payload, tx).await })
    }

    async fn event(&mut self) -> ReceiverEvent {
        timeout(Duration::from_secs(10), self.events.recv()).await.unwrap().unwrap()
    }

    async fn ask(&mut self) -> IncomingAsk {
        match self.event().await {
            ReceiverEvent::Ask(ask) => ask,
            other => panic!("expected a question, got {other:?}"),
        }
    }

    /// Skips progress events.
    async fn outcome(&mut self) -> ReceiverEvent {
        loop {
            match self.event().await {
                ReceiverEvent::Progress { .. } => {}
                other => return other,
            }
        }
    }
}

async fn sends_files_and_folders(flags: u16) {
    let mut rig = Rig::new(flags).await;
    let noise: Vec<u8> = (0..3_000_000).map(|_| rand::random()).collect();
    let photo = rig.file("photo.jpg", &noise);
    rig.file("folder/deep/a.txt", b"hello");
    let paths = vec![photo, rig.dir.path().join("folder")];
    for round in ["", " (2)"] {
        let sending = rig.send(Payload::Files(paths.clone()));
        let ask = rig.ask().await;
        assert_eq!(ask.sender, "Sender");
        assert_eq!(ask.files.len(), 2);
        assert_eq!(ask.files[0].size, Some(3_000_000));
        assert!(ask.files[1].is_dir);
        ask.reply.send(Decision::Accept).unwrap();
        sending.await.unwrap().unwrap();
        let ReceiverEvent::Finished { paths, .. } = rig.outcome().await else { panic!() };
        assert_eq!(paths.len(), 2);
        let inbox = rig.inbox();
        assert!(std::fs::read(inbox.join(format!("photo{round}.jpg"))).unwrap() == noise);
        let text = std::fs::read(inbox.join(format!("folder{round}/deep/a.txt"))).unwrap();
        assert_eq!(text, b"hello");
    }
    assert_eq!(std::fs::read_dir(rig.inbox()).unwrap().count(), 4, "no staging folder is left");
}

#[tokio::test(flavor = "multi_thread")]
async fn sends_with_dvzip() {
    sends_files_and_folders(DVZIP).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sends_with_gzip() {
    sends_files_and_folders(0).await;
}

#[tokio::test]
async fn sends_links() {
    let mut rig = Rig::new(0).await;
    let sending = rig.send(Payload::Link("https://example.com/".into()));
    let ask = rig.ask().await;
    assert_eq!(ask.links, ["https://example.com/"]);
    ask.reply.send(Decision::Accept).unwrap();
    sending.await.unwrap().unwrap();
    assert!(matches!(rig.event().await, ReceiverEvent::Finished { .. }));
}

#[tokio::test]
async fn declining_transfers_nothing() {
    let mut rig = Rig::new(0).await;
    let payload = Payload::Files(vec![rig.file("a", b"x")]);
    let sending = rig.send(payload.clone());
    rig.ask().await.reply.send(Decision::Decline).unwrap();
    assert!(matches!(sending.await.unwrap(), Err(Error::Declined)));
    // Ignoring the question declines as well.
    let sending = rig.send(payload);
    drop(rig.ask().await);
    assert!(matches!(sending.await.unwrap(), Err(Error::Declined)));
    assert!(!rig.inbox().exists());
}

#[tokio::test]
async fn question_closes_when_the_sender_cancels() {
    let mut rig = Rig::new(0).await;
    let sending = rig.send(Payload::Files(vec![rig.file("a", b"x")]));
    let mut ask = rig.ask().await;
    sending.abort();
    timeout(Duration::from_secs(5), ask.reply.closed()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_upload_leaves_nothing_behind() {
    let mut rig = Rig::new(0).await;
    let noise: Vec<u8> =
        (0..60_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    let sending = rig.send(Payload::Files(vec![rig.file("big", &noise)]));
    rig.ask().await.reply.send(Decision::Accept).unwrap();
    assert!(matches!(rig.event().await, ReceiverEvent::Progress { .. }));
    sending.abort();
    assert!(matches!(rig.outcome().await, ReceiverEvent::Failed { .. }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(std::fs::read_dir(rig.inbox()).unwrap().count(), 0);
}

#[tokio::test]
async fn missing_file_is_reported_before_asking() {
    let mut rig = Rig::new(0).await;
    let result = rig.send(Payload::Files(vec!["/nonexistent".into()])).await.unwrap();
    assert!(matches!(result, Err(Error::Io(_))));
    assert!(rig.events.try_recv().is_err());
}
