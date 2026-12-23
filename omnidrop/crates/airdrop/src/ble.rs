//! The Bluetooth advert that makes nearby Apple devices turn their AWDL radio on.
//!
//! An idle iPhone does not listen on AWDL. It does so for a short time after it sees this
//! advert, so a sender has to broadcast it while looking for receivers. A receiver needs no
//! Bluetooth.

use crate::Result;

/// Broadcasts until dropped.
pub struct WakeAdvert {
    #[cfg(target_os = "linux")]
    _handle: bluer::adv::AdvertisementHandle,
}

/// AirDrop's entry in Apple's manufacturer data: type 5, length 18, eight zero bytes, version 1,
/// four truncated contact hashes and a zero byte. The hashes stay zero: ours would mean nothing
/// to the other device, and one that is visible to everyone wakes up regardless.
#[cfg(any(target_os = "linux", test))]
const PAYLOAD: [u8; 20] = [0x05, 0x12, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];

impl WakeAdvert {
    #[cfg(target_os = "linux")]
    pub async fn start() -> Result<Self> {
        use bluer::adv::{Advertisement, Type};
        use std::time::Duration;

        let bt = |e: bluer::Error| crate::Error::Bluetooth(e.to_string());
        let adapter =
            bluer::Session::new().await.map_err(bt)?.default_adapter().await.map_err(bt)?;
        if !adapter.is_powered().await.map_err(bt)? {
            return Err(crate::Error::Bluetooth("the adapter is turned off".into()));
        }
        const APPLE: u16 = 0x004c;
        let advert = |interval: Option<Duration>| Advertisement {
            advertisement_type: Type::Peripheral,
            manufacturer_data: [(APPLE, PAYLOAD.to_vec())].into(),
            min_interval: interval,
            max_interval: interval,
            ..Default::default()
        };
        // Older BlueZ versions and adapters reject a custom interval.
        let handle = match adapter.advertise(advert(Some(Duration::from_millis(100)))).await {
            Ok(handle) => handle,
            Err(_) => adapter.advertise(advert(None)).await.map_err(bt)?,
        };
        Ok(Self { _handle: handle })
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn start() -> Result<Self> {
        Err(crate::Error::Unsupported("not implemented on this system".into()))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn declared_length_matches() {
        assert_eq!(super::PAYLOAD[1] as usize, super::PAYLOAD.len() - 2);
    }
}
