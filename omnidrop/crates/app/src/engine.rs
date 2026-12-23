//! Discovery and transfers, shared by the window and the command line.

use crate::Options;
use airdrop::{
    Advertiser, DEFAULT_PORT, Found, Identity, Link, Payload, Peer, Receiver, ReceiverEvent,
    SendProgress, WakeAdvert,
};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::future::pending;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{interval, sleep};

const LINK_POLL: Duration = Duration::from_secs(2);
/// Receivers answer queries every few seconds. One that is silent for this long has left.
const PEER_LIFETIME: Duration = Duration::from_secs(15);
/// How soon to ask a device again that did not tell its name or did not answer.
const RETRY_NAME: Duration = Duration::from_secs(5);

/// Runs a receiver until dropped, after calling `on_ready` once it can be reached. It is announced only when it is on the AWDL link.
pub async fn receive(
    options: &Options,
    me: &Identity,
    events: UnboundedSender<ReceiverEvent>,
    on_ready: impl FnOnce(),
) -> Result<()> {
    let receiver = Receiver::new(me.clone(), options.dir(), events)?;
    let link = match options.listen {
        Some(_) => None,
        None => Some(Link::find(&options.interface)?),
    };
    let mut addr = match (options.listen, &link) {
        (Some(addr), _) => addr,
        (None, Some(link)) => link.socket_addr(DEFAULT_PORT),
        (None, None) => unreachable!("link is looked up without --listen"),
    };
    let listener = match TcpListener::bind(addr).await {
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && link.is_some() => {
            // Senders learn the port from the announcement, so any other will do.
            addr.set_port(0);
            TcpListener::bind(addr).await
        }
        other => other,
    }
    .with_context(|| format!("cannot listen on {addr}"))?;
    let port = listener.local_addr()?.port();
    let _advertiser = match &link {
        Some(link) => Some(Advertiser::start(link, &me.id, port)?),
        None => None,
    };
    on_ready();
    receiver.serve(listener).await;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Nearby {
    /// Devices that can be sent to, sorted by name.
    pub peers: Vec<Peer>,
    /// Devices that are there but only accept their contacts.
    pub hidden: usize,
}

struct Seen {
    found: Found,
    last: Instant,
    next_try: Instant,
    /// `Some(None)` is a device that would not tell its name.
    answer: Option<Option<Peer>>,
}

/// Keeps `changed` informed about nearby devices until dropped.
pub async fn watch(
    options: &Options,
    me: &Identity,
    changed: UnboundedSender<Nearby>,
) -> Result<()> {
    let (found_tx, mut found) = mpsc::unbounded_channel();
    let fixed =
        options.peer.iter().map(|addr| Found { id: addr.to_string(), addr: *addr, flags: 0 });
    let fixed: Vec<_> = fixed.collect();
    let browsing = async {
        if !fixed.is_empty() {
            return pending().await;
        }
        airdrop::browse(Link::find(&options.interface)?, found_tx).await
    };
    let waking = async {
        if fixed.is_empty() {
            keep_awake().await;
        }
        pending::<()>().await;
    };
    let tracking = async {
        let mut seen: HashMap<String, Seen> = HashMap::new();
        let mut asking: JoinSet<(String, Option<Option<Peer>>)> = JoinSet::new();
        let mut tick = interval(Duration::from_secs(1));
        let mut last = Nearby::default();
        let _ = changed.send(last.clone());
        loop {
            let mut batch = Vec::new();
            tokio::select! {
                Some(f) = found.recv() => batch.push(f),
                Some(Ok((id, answer))) = asking.join_next() => {
                    if let Some(s) = seen.get_mut(&id) {
                        s.answer = answer.or(s.answer.take());
                    }
                }
                _ = tick.tick() => batch.extend(fixed.iter().cloned()),
            }
            let now = Instant::now();
            for f in batch.into_iter().filter(|f| f.id != me.id) {
                let s = seen.entry(f.id.clone()).or_insert_with(|| Seen {
                    found: f.clone(),
                    last: now,
                    next_try: now,
                    answer: None,
                });
                s.last = now;
                if s.found != f {
                    // It moved to another address or port, so its old answer is useless.
                    s.found = f;
                    s.answer = None;
                    s.next_try = now;
                }
                if !matches!(s.answer, Some(Some(_))) && now >= s.next_try {
                    s.next_try = now + RETRY_NAME;
                    let f = s.found.clone();
                    asking.spawn(async move {
                        let answer = airdrop::discover(&f).await;
                        if let Err(e) = &answer {
                            tracing::debug!("{} did not answer: {e}", f.addr);
                        }
                        (f.id, answer.ok())
                    });
                }
            }
            seen.retain(|_, s| now - s.last < PEER_LIFETIME);
            let mut peers: Vec<Peer> = seen.values().filter_map(|s| s.answer.clone()?).collect();
            peers.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
            let hidden = seen.values().filter(|s| matches!(s.answer, Some(None))).count();
            let nearby = Nearby { peers, hidden };
            if nearby != last {
                last = nearby.clone();
                let _ = changed.send(nearby);
            }
        }
    };
    tokio::select! {
        result = browsing => Ok(result?),
        () = waking => Ok(()),
        () = tracking => Ok(()),
    }
}

/// Broadcasts the wake-up advert, starting over if Bluetooth is turned on later.
async fn keep_awake() {
    let mut warned = false;
    loop {
        match WakeAdvert::start().await {
            Ok(_advert) => return pending().await,
            Err(e) if !warned => {
                warned = true;
                tracing::warn!("idle devices may not show up: {e}");
            }
            Err(_) => {}
        }
        sleep(Duration::from_secs(10)).await;
    }
}

// ---- for the window ----

pub enum Command {
    SetVisible(bool),
    Send { id: u64, peer: Peer, payload: Payload },
    Cancel(u64),
}

pub enum Event {
    /// Whether the AWDL link is usable, with the reason if not.
    Link(Result<(), String>),
    /// Whether this computer can receive at the moment, with the reason if that failed. Sent
    /// whenever the receiver starts or stops, which ends all incoming transfers.
    Receiving(Result<bool, String>),
    Nearby(Nearby),
    Incoming(ReceiverEvent),
    Progress {
        id: u64,
        progress: SendProgress,
    },
    Sent {
        id: u64,
        result: Result<(), String>,
    },
}

/// Runs discovery and transfers for the window. `emit` is called from this future.
///
/// The AWDL link may come and go while the window is open, so it is checked all the time and
/// everything that depends on it is restarted.
pub async fn run(
    options: Options,
    me: Identity,
    mut commands: UnboundedReceiver<Command>,
    emit: impl Fn(Event),
) {
    let (tx, mut events) = mpsc::unbounded_channel();
    let mut link: Option<Result<Link, String>> = None;
    let mut visible = true;
    let mut receiving: Option<AbortHandle> = None;
    let mut watching: Option<AbortHandle> = None;
    let mut sending: HashMap<u64, AbortHandle> = HashMap::new();
    let mut tick = interval(LINK_POLL);
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                None => return,
                Some(Command::SetVisible(v)) => {
                    visible = v;
                    if let Some(old) = receiving.take() {
                        old.abort();
                    }
                }
                Some(Command::Cancel(id)) => {
                    if let Some(task) = sending.remove(&id) {
                        task.abort();
                    }
                }
                Some(Command::Send { id, peer, payload }) => {
                    let task = tokio::spawn(send(id, me.clone(), peer, payload, tx.clone()));
                    sending.insert(id, task.abort_handle());
                }
            },
            Some(event) = events.recv() => {
                if let Event::Sent { id, .. } = &event {
                    sending.remove(id);
                }
                emit(event);
                continue;
            }
            _ = tick.tick() => {}
        }

        let now = Link::find(&options.interface).map_err(|e| e.to_string());
        if link.as_ref() != Some(&now) {
            emit(Event::Link(now.as_ref().map(|_| ()).map_err(Clone::clone)));
            link = Some(now);
            for task in [receiving.take(), watching.take()].into_iter().flatten() {
                task.abort();
            }
            emit(Event::Nearby(Nearby::default()));
        }
        let linked = matches!(link, Some(Ok(_)));
        let can_receive = visible && (linked || options.listen.is_some());
        if can_receive && receiving.as_ref().is_none_or(AbortHandle::is_finished) {
            let (options, me, tx) = (options.clone(), me.clone(), tx.clone());
            let task = tokio::spawn(async move {
                let (incoming, mut received) = mpsc::unbounded_channel();
                let on_ready = || drop(tx.send(Event::Receiving(Ok(true))));
                let forward = async {
                    while let Some(event) = received.recv().await {
                        let _ = tx.send(Event::Incoming(event));
                    }
                };
                let (result, ()) =
                    tokio::join!(receive(&options, &me, incoming, on_ready), forward);
                if let Err(e) = result {
                    let _ = tx.send(Event::Receiving(Err(format!("{e:#}"))));
                }
            });
            receiving = Some(task.abort_handle());
        } else if !can_receive {
            emit(Event::Receiving(Ok(false)));
        }
        let can_watch = linked || !options.peer.is_empty();
        if can_watch && watching.as_ref().is_none_or(AbortHandle::is_finished) {
            let (options, me, tx) = (options.clone(), me.clone(), tx.clone());
            let task = tokio::spawn(async move {
                let (changed, mut nearby) = mpsc::unbounded_channel();
                let forward = async {
                    while let Some(n) = nearby.recv().await {
                        let _ = tx.send(Event::Nearby(n));
                    }
                };
                let (result, ()) = tokio::join!(watch(&options, &me, changed), forward);
                if let Err(e) = result {
                    tracing::warn!("searching for devices failed: {e:#}");
                }
            });
            watching = Some(task.abort_handle());
        }
    }
}

async fn send(id: u64, me: Identity, peer: Peer, payload: Payload, events: UnboundedSender<Event>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let forward = async {
        while let Some(progress) = rx.recv().await {
            let _ = events.send(Event::Progress { id, progress });
        }
    };
    let (result, ()) = tokio::join!(airdrop::send(&me, &peer, payload, tx), forward);
    let result = result.map_err(|e| e.to_string());
    let _ = events.send(Event::Sent { id, result });
}
