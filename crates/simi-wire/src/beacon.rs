//! The agent's identity beacon (`dxsky_agent/identity_beacon.py`): a UDP datagram sent beside the
//! MAVLink beacon, saying "I am device X and fly as sysid N", signed by the device key. Six ASCII
//! lines, no trailing newline: scheme, device_id, public key, sysid, timestamp_ms, signature over the
//! first five.

use std::fmt;
use std::num::NonZeroU8;

use crate::signing::{CLOCK_SKEW_S, DeviceKey, SIGNATURE_BYTES, b64url_decode};

pub const BEACON_SCHEME: &str = "dxsky-beacon-v1";
pub const BEACON_MAX_BYTES: usize = 512;

/// A beacon whose signature checked out against the key it carries, and whose device_id is the one
/// that key derives. Whether it is fresh depends on the listener's clock and on the last timestamp it
/// accepted from this device, so the listener asks [`Self::fresh`] before it believes the claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeaconIdentity {
    pub device: DeviceKey,
    pub sysid: NonZeroU8,
    pub timestamp_ms: u64,
}

impl BeaconIdentity {
    /// The rest of the old GCS's `_identity_verdict`, after the signature: the timestamp is within
    /// [`CLOCK_SKEW_S`] of `now_ms`, and later than `last_ms`, the last one accepted from this device.
    /// The listener records `timestamp_ms` as the new `last_ms` only when this passes, so a forged or
    /// replayed beacon never moves it.
    pub fn fresh(&self, now_ms: u64, last_ms: Option<u64>) -> Result<(), NotFresh> {
        if self.timestamp_ms.abs_diff(now_ms) > CLOCK_SKEW_S * 1000 {
            return Err(NotFresh::Stale);
        }
        if last_ms.is_some_and(|last| self.timestamp_ms <= last) {
            return Err(NotFresh::Replay);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotFresh {
    /// The vehicle's clock is more than two minutes from the GCS's.
    Stale,
    /// Not later than a beacon already accepted from this device.
    Replay,
}

impl fmt::Display for NotFresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stale => "the beacon's clock is more than two minutes from ours",
            Self::Replay => "the beacon is not newer than one already accepted",
        })
    }
}

impl std::error::Error for NotFresh {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeaconRejected {
    /// Not six lines of the expected shape. Every value has one spelling, so a number with a leading
    /// zero or a trailing newline is refused rather than read two ways.
    Malformed,
    /// The device_id is not the one the carried key derives.
    DeviceIdMismatch,
    /// The signature does not cover the first five lines under the carried key.
    BadSignature,
}

impl fmt::Display for BeaconRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "not an identity beacon",
            Self::DeviceIdMismatch => "the beacon's device_id does not come from its key",
            Self::BadSignature => "the beacon's signature does not match",
        })
    }
}

impl std::error::Error for BeaconRejected {}

/// Parses one datagram and checks its signature, as the old GCS's `parse_beacon_identity` and the
/// signature step of `_identity_verdict` did. Freshness is [`BeaconIdentity::fresh`].
pub fn parse_beacon(datagram: &[u8]) -> Result<BeaconIdentity, BeaconRejected> {
    use BeaconRejected::Malformed;
    if datagram.len() > BEACON_MAX_BYTES || !datagram.is_ascii() {
        return Err(Malformed);
    }
    let text = std::str::from_utf8(datagram).map_err(|_| Malformed)?;
    let fields: Vec<&str> = text.split('\n').collect();
    let [scheme, device_id, public_key, sysid, timestamp, signature] = fields[..] else {
        return Err(Malformed);
    };
    if scheme != BEACON_SCHEME {
        return Err(Malformed);
    }
    let sysid = canonical_decimal(sysid)
        .and_then(|value| u8::try_from(value).ok())
        .and_then(NonZeroU8::new)
        .ok_or(Malformed)?;
    let timestamp_ms = canonical_decimal(timestamp).ok_or(Malformed)?;
    let device = DeviceKey::parse(public_key).map_err(|_| Malformed)?;
    let signature = b64url_decode::<SIGNATURE_BYTES>(signature).map_err(|_| Malformed)?;
    if device.device_id() != device_id {
        return Err(BeaconRejected::DeviceIdMismatch);
    }
    let message = fields[..5].join("\n");
    if !device.verifies(message.as_bytes(), &signature) {
        return Err(BeaconRejected::BadSignature);
    }
    Ok(BeaconIdentity {
        device,
        sysid,
        timestamp_ms,
    })
}

fn canonical_decimal(text: &str) -> Option<u64> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits || (text.len() > 1 && text.starts_with('0')) {
        return None;
    }
    text.parse().ok()
}
