# OmniDrop

Share files with nearby devices from Windows and Linux. The goal is one app for AirDrop, Quick
Share, LocalSend and AirPlay. "OmniDrop" is a working name.

| Protocol | Linux | Windows |
| --- | --- | --- |
| AirDrop | send and receive, needs an AWDL daemon | not possible yet, see below |
| LocalSend | planned | planned |
| Quick Share | planned | planned |
| AirPlay receiver | planned | planned |

**Not yet tested with a real iPhone or Mac, or over real AWDL.** The AirDrop code is tested against
itself and against [OpenDrop](https://github.com/seemoo-lab/opendrop) 0.13. The parts that only
iOS 26 needs follow published reports by other projects.

Known problem: OpenDrop on Linux cannot send to OmniDrop. It puts an address such as
`fe80::1%awdl0` in the TLS server name field, which the TLS library used here (rustls) rejects.
Sending from OmniDrop to OpenDrop works.

## AirDrop needs an AWDL link

AirDrop runs over AWDL, Apple's own peer-to-peer Wi-Fi. OmniDrop does not include it. A separate
daemon has to provide it as a network interface, normally `awdl0`:

- [OWL](https://github.com/seemoo-lab/owl) is the original. It needs a Wi-Fi card with active
  monitor mode and frame injection, and takes over the card while it runs:
  `sudo owl -i wlan0 -c 149`
- [airdrop-mt7921](https://github.com/jedbillyb/airdrop-mt7921) documents using OWL with MediaTek
  MT7921 and MT7922 cards and iOS 26.
- [airdropd](https://github.com/alexfrih/airdropd) and
  [omdrop-owl](https://github.com/t4t5/omdrop-owl) have their own AWDL daemons and lists of
  supported cards. They also have their own AirDrop receivers, which must not run at the same time.

OmniDrop itself runs as a normal user and starts using the interface as soon as it appears. If you
have a firewall, allow UDP port 5353 and TCP port 8771 on `awdl0`.

Windows has no AWDL driver, so the app starts there but cannot reach Apple devices.

## Use

Build with Rust 1.92 or newer. On Debian and Ubuntu, first install `libdbus-1-dev`, `pkg-config`
and `libxkbcommon-x11-0`.

```sh
cargo run --release                                # the window
cargo run --release -- doctor                      # check what is missing for AirDrop
cargo run --release -- receive                     # asks before each transfer
cargo run --release -- find
cargo run --release -- send --to "Mika's iPhone" photo.jpg folder/
cargo run --release -- send --to "Mika's iPhone" https://example.com
```

On the iPhone or Mac, set AirDrop to "Everyone for 10 Minutes". "Contacts Only" cannot work,
because it needs a certificate that Apple issues to its own devices.

On Wayland, dragging files into the window does not work yet; use the buttons.

## Security

- Nothing is saved before you accept, and the acceptance is valid for that one connection only.
- **The sender's name is not verified.** Anyone nearby can call themselves anything. In "Everyone"
  mode, AirDrop encrypts transfers but does not prove who is on the other end.
- While receiving is on, everyone nearby can see this computer's name.
- Received files never replace existing ones, and links inside a transfer are not created.

## Development

- `crates/airdrop`: the protocol, usable as a library
- `crates/app`: the window and the command line

`cargo test --workspace` needs no special hardware. To try the app without AWDL, connect two
instances directly:

```sh
cargo run -- --name Left --listen 127.0.0.1:9001 --peer 127.0.0.1:9002
cargo run -- --name Right --listen 127.0.0.1:9002 --peer 127.0.0.1:9001 --dir /tmp/right
```

`RUST_LOG=airdrop=debug` logs each request and its headers.

Licensed under GPL-3.0, like the rest of this repository.
