//! Checking the parts of the system that AirDrop depends on.

use airdrop::Link;

pub struct Check {
    pub label: &'static str,
    pub result: Result<String, String>,
}

/// Runs external commands, so call it off the UI thread.
pub fn checks(interface: &str) -> Vec<Check> {
    let link = Check {
        label: "AWDL link",
        result: match Link::find(interface) {
            Ok(link) => Ok(format!("{} is up ({})", link.name, link.addr)),
            Err(e) => Err(e.to_string()),
        },
    };
    #[cfg(target_os = "linux")]
    return vec![link, monitor_mode(), bluetooth()];
    #[cfg(not(target_os = "linux"))]
    vec![link]
}

#[cfg(target_os = "linux")]
fn monitor_mode() -> Check {
    let result = match std::process::Command::new("iw").arg("list").output() {
        Err(_) => Err("cannot tell: the iw tool is not installed".into()),
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            if text.contains("* monitor") {
                Ok("supports monitor mode; whether AWDL works also depends on the chip".into())
            } else if text.trim().is_empty() {
                Err("no Wi-Fi card found".into())
            } else {
                Err("does not support monitor mode, which AWDL daemons need".into())
            }
        }
    };
    Check { label: "Wi-Fi card", result }
}

#[cfg(target_os = "linux")]
fn bluetooth() -> Check {
    let found = std::fs::read_dir("/sys/class/bluetooth").is_ok_and(|mut d| d.next().is_some());
    let result = if found {
        Ok("adapter found; used to wake nearby devices when sending".into())
    } else {
        Err("no adapter: receiving works, but idle devices will not show up for sending".into())
    };
    Check { label: "Bluetooth", result }
}
