// A release build is a window, not a console program. `attach_console` keeps the commands usable.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod cli;
mod engine;
mod gui;
mod setup;

use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use std::path::PathBuf;

/// Share files with nearby devices. Without a command, opens the window.
#[derive(Parser)]
#[command(version)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    options: Options,
}

#[derive(clap::Args, Clone)]
struct Options {
    /// Name shown to other devices [default: this computer's name]
    #[arg(long, global = true)]
    name: Option<String>,
    /// Folder for received files [default: the downloads folder]
    #[arg(long, global = true)]
    dir: Option<PathBuf>,
    /// Network interface provided by the AWDL daemon
    #[arg(long, global = true, default_value = airdrop::link::DEFAULT_INTERFACE)]
    interface: String,
    /// For testing without AWDL: receive on this address and do not announce it
    #[arg(long, global = true, hide_short_help = true)]
    listen: Option<SocketAddr>,
    /// For testing without AWDL: treat the receiver at this address as nearby
    #[arg(long, global = true, hide_short_help = true)]
    peer: Vec<SocketAddr>,
}

impl Options {
    fn name(&self) -> String {
        self.name.clone().unwrap_or_else(|| {
            let host = gethostname::gethostname().to_string_lossy().into_owned();
            if host.is_empty() { "Computer".into() } else { host }
        })
    }

    fn dir(&self) -> PathBuf {
        let home = || dirs::home_dir().unwrap_or_default().join("Downloads");
        self.dir.clone().or_else(dirs::download_dir).unwrap_or_else(home)
    }
}

#[derive(Subcommand)]
enum Command {
    /// Receive files, asking before each transfer
    Receive {
        /// Accept everything from anyone nearby without asking
        #[arg(long)]
        yes: bool,
    },
    /// List nearby devices
    Find {
        /// Seconds to search
        #[arg(long, default_value_t = 15)]
        seconds: u64,
    },
    /// Send files, folders or one link
    Send {
        /// The receiver's name, or the start of it
        #[arg(long)]
        to: String,
        /// Seconds to wait for the receiver to appear
        #[arg(long, default_value_t = 45)]
        seconds: u64,
        #[arg(required = true)]
        items: Vec<String>,
    },
    /// Check what this computer needs for AirDrop
    Doctor,
}

fn main() -> anyhow::Result<()> {
    attach_console();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "warn,airdrop=info,omnidrop=info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
    let args = Args::parse();
    match args.command {
        None => gui::run(args.options),
        Some(command) => cli::run(command, args.options),
    }
}

/// Connects the output of a release build to the console it was started from, if any.
fn attach_console() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        // SAFETY: takes no pointers. Fails harmlessly if there is no console.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
}
