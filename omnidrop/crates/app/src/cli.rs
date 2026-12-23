use crate::{Command, Options, engine, setup};
use airdrop::{Decision, Identity, Payload, Peer, ReceiverEvent, SendProgress};
use anyhow::{Result, bail};
use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};

pub fn run(command: Command, options: Options) -> Result<()> {
    if let Command::Doctor = command {
        return doctor(&options);
    }
    let me = Identity::new(options.name());
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(async {
        let work = async {
            match command {
                Command::Receive { yes } => receive(&options, &me, yes).await,
                Command::Find { seconds } => find(&options, &me, seconds).await,
                Command::Send { to, seconds, items } => {
                    let payload = parse_items(items)?;
                    let peer = wait_for(&options, &me, &to, seconds).await?;
                    send(&me, &peer, payload).await
                }
                Command::Doctor => unreachable!("handled above"),
            }
        };
        tokio::select! {
            result = work => result,
            _ = tokio::signal::ctrl_c() => Ok(()),
        }
    });
    // A question may still be waiting for a line of input, which cannot be interrupted.
    runtime.shutdown_background();
    result
}

fn doctor(options: &Options) -> Result<()> {
    for check in setup::checks(&options.interface) {
        let (mark, text) = match &check.result {
            Ok(text) => ("ok     ", text),
            Err(text) => ("missing", text),
        };
        println!("{mark}  {}: {text}", check.label);
    }
    Ok(())
}

/// Removes control characters, so that a remote device cannot send commands to the terminal.
fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { '\u{fffd}' } else { c }).collect()
}

async fn receive(options: &Options, me: &Identity, yes: bool) -> Result<()> {
    let (tx, mut events) = mpsc::unbounded_channel();
    let handle = async {
        while let Some(event) = events.recv().await {
            match event {
                ReceiverEvent::Ask(mut ask) => {
                    let names: Vec<_> =
                        ask.files.iter().map(|f| &f.name).chain(&ask.links).collect();
                    println!("{} wants to send:", clean(&ask.sender));
                    names.iter().for_each(|n| println!("  {}", clean(n)));
                    let accept = yes
                        || tokio::select! {
                            answer = confirm() => answer,
                            () = ask.reply.closed() => {
                                println!("\nThe sender gave up. Press Enter to continue.");
                                false
                            }
                        };
                    let decision = if accept { Decision::Accept } else { Decision::Decline };
                    let _ = ask.reply.send(decision);
                }
                ReceiverEvent::Progress { .. } => {}
                ReceiverEvent::Finished { paths, .. } => {
                    println!("Done.");
                    paths.iter().for_each(|p| println!("  {}", p.display()));
                }
                ReceiverEvent::Failed { error, .. } => println!("Failed: {error}"),
            }
        }
    };
    let on_ready = || {
        let dir = options.dir();
        println!("Receiving as \"{}\" into {}. Press Ctrl+C to stop.", me.name, dir.display());
    };
    tokio::join!(engine::receive(options, me, tx, on_ready), handle).0
}

async fn confirm() -> bool {
    print!("Accept? [y/N] ");
    let _ = std::io::stdout().flush();
    let (tx, rx) = oneshot::channel();
    // Not `spawn_blocking`: the runtime would wait for the read when it shuts down.
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        let _ = tx.send(matches!(line.trim(), "y" | "Y" | "yes"));
    });
    rx.await.unwrap_or(false)
}

async fn find(options: &Options, me: &Identity, seconds: u64) -> Result<()> {
    let (tx, mut changes) = mpsc::unbounded_channel::<engine::Nearby>();
    let mut shown = HashSet::new();
    let mut hidden = 0;
    let print = async {
        while let Some(nearby) = changes.recv().await {
            hidden = hidden.max(nearby.hidden);
            for peer in nearby.peers {
                if shown.insert(peer.id.clone()) {
                    println!("{}", clean(&peer.name));
                }
            }
        }
    };
    tokio::select! {
        result = engine::watch(options, me, tx) => result?,
        () = print => {}
        () = sleep(Duration::from_secs(seconds)) => {}
    }
    if hidden > 0 {
        println!("{hidden} more nearby, but not visible to everyone.");
    } else if shown.is_empty() {
        println!("No devices found.");
    }
    Ok(())
}

fn parse_items(items: Vec<String>) -> Result<Payload> {
    let is_link = |s: &str| s.starts_with("https://") || s.starts_with("http://");
    match items.as_slice() {
        [link] if is_link(link) => Ok(Payload::Link(link.clone())),
        items if items.iter().any(|i| is_link(i)) => bail!("a link has to be sent on its own"),
        items => {
            let paths: Vec<PathBuf> = items.iter().map(PathBuf::from).collect();
            if let Some(missing) = paths.iter().find(|p| !p.exists()) {
                bail!("{} does not exist", missing.display());
            }
            Ok(Payload::Files(paths))
        }
    }
}

async fn wait_for(options: &Options, me: &Identity, name: &str, seconds: u64) -> Result<Peer> {
    println!("Looking for {name}...");
    let (tx, mut changes) = mpsc::unbounded_channel::<engine::Nearby>();
    let wanted = name.to_lowercase();
    let search = async {
        while let Some(nearby) = changes.recv().await {
            let matching = |p: &&Peer| p.name.to_lowercase().starts_with(&wanted);
            let mut matches = nearby.peers.iter().filter(matching);
            match (matches.next(), matches.next()) {
                (Some(peer), None) => return Ok(peer.clone()),
                (Some(_), Some(_)) => bail!("several devices match \"{name}\""),
                _ => {}
            }
        }
        bail!("the search ended early")
    };
    let search = async {
        tokio::select! {
            result = engine::watch(options, me, tx) => {
                result?;
                bail!("the search ended early")
            }
            found = search => found,
        }
    };
    match timeout(Duration::from_secs(seconds), search).await {
        Ok(result) => result,
        Err(_) => bail!("{name} did not appear; it has to be awake and visible to everyone"),
    }
}

async fn send(me: &Identity, peer: &Peer, payload: Payload) -> Result<()> {
    let (tx, mut progress) = mpsc::unbounded_channel();
    let print = async {
        let mut last = None;
        while let Some(p) = progress.recv().await {
            match p {
                SendProgress::Waiting => println!("Waiting for {} to accept...", clean(&peer.name)),
                SendProgress::Sending { sent, total } => {
                    let percent = (sent * 100).checked_div(total).unwrap_or(100);
                    if last.replace(percent) != Some(percent) {
                        print!("\r{percent:3}%");
                        let _ = std::io::stdout().flush();
                    }
                }
            }
        }
        if last.is_some() {
            println!();
        }
    };
    let (result, ()) = tokio::join!(airdrop::send(me, peer, payload, tx), print);
    result?;
    println!("Sent.");
    Ok(())
}
