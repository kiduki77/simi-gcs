//! Device identity alerts (spec OPS-14, `backend/fleet/identity_alerts.py`): a paired device that
//! did not prove its paired key, by a response signature or by its TLS certificate, and a device
//! whose encryption key a re-pairing replaced.
//!
//! An alert is evidence, not a decision. Acknowledging one records who saw it; it pins no new key
//! and lets no unverified response through. The signature failure is a live condition kept in
//! memory: each failing exchange raises it and the first response that verifies again clears it.
//! The key change is a stored fact the registry keeps until an admin acknowledges it.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlertCode {
    /// A response was not signed by the paired key, or the agent's TLS certificate was not the
    /// paired key. Not proof the key changed.
    ResponseAuthenticationFailed,
    /// A re-pairing replaced the device's encryption key with one of a later epoch.
    EncryptionKeyChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IdentityAlert {
    pub code: AlertCode,
    /// Unix milliseconds.
    pub first_seen_at: i64,
    /// Unix milliseconds.
    pub last_seen_at: i64,
    /// The new key's epoch, for `encryption_key_changed`.
    pub epoch: Option<u64>,
    pub acknowledged: Option<Acknowledgement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Acknowledgement {
    /// The account that acknowledged.
    pub by: String,
    /// Unix milliseconds.
    pub at: i64,
}

/// The identity alerts of the device paired for a sysid. Empty when its identity holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IdentityAlerts {
    pub sysid: u8,
    pub device_id: String,
    pub alerts: Vec<IdentityAlert>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AcknowledgeAlert {
    pub code: AlertCode,
}

/// Response signature and TLS pin failures by device id.
#[derive(Default)]
pub(crate) struct ResponseAuthentication(Mutex<HashMap<String, IdentityAlert>>);

impl ResponseAuthentication {
    /// One signed exchange with `device_id` whose response did or did not verify.
    pub(crate) fn observe(&self, device_id: &str, verified: bool, now_ms: i64) {
        let mut alerts = self.0.lock().expect("alert lock");
        if verified {
            if alerts.remove(device_id).is_some() {
                tracing::info!(device_id, "device responses verify again");
            }
            return;
        }
        alerts
            .entry(device_id.to_owned())
            .and_modify(|alert| alert.last_seen_at = now_ms)
            .or_insert_with(|| {
                tracing::warn!(device_id, "device response signature failed");
                IdentityAlert {
                    code: AlertCode::ResponseAuthenticationFailed,
                    first_seen_at: now_ms,
                    last_seen_at: now_ms,
                    epoch: None,
                    acknowledged: None,
                }
            });
    }

    pub(crate) fn alert(&self, device_id: &str) -> Option<IdentityAlert> {
        self.0.lock().expect("alert lock").get(device_id).cloned()
    }

    /// Marks the open failure seen by `by`. `None` when there is none.
    pub(crate) fn acknowledge(&self, device_id: &str, by: &str, now_ms: i64) -> Option<()> {
        let mut alerts = self.0.lock().expect("alert lock");
        let alert = alerts.get_mut(device_id)?;
        alert.acknowledged = Some(Acknowledgement {
            by: by.to_owned(),
            at: now_ms,
        });
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_lasts_until_a_response_verifies() {
        let alerts = ResponseAuthentication::default();
        alerts.observe("dev", true, 1);
        assert_eq!(alerts.alert("dev"), None);
        alerts.observe("dev", false, 2);
        alerts.observe("dev", false, 5);
        let open = alerts.alert("dev").unwrap();
        assert_eq!((open.first_seen_at, open.last_seen_at), (2, 5));

        alerts.acknowledge("dev", "admin", 6).unwrap();
        alerts.observe("dev", false, 7);
        assert_eq!(
            alerts.alert("dev").unwrap().acknowledged,
            Some(Acknowledgement {
                by: "admin".to_owned(),
                at: 6
            }),
            "a later failure keeps the acknowledgement of the same episode"
        );

        alerts.observe("dev", true, 8);
        assert_eq!(alerts.alert("dev"), None);
        assert_eq!(alerts.acknowledge("dev", "admin", 9), None);
    }
}
