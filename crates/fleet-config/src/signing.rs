//! MAVLink signing per vehicle (spec FLT-23, FLT-24, appendix B `SigningStage`, `SigningEnforce`,
//! `SigningRelax`, `SigningRotate`, `SigningRotateResume`).
//!
//! Each vehicle has its own key, so a vehicle's key opens no other vehicle. The GCS keeps it in
//! `gcs-secrets.json` and every link verifies the vehicle's frames with it. A vehicle with a
//! paired companion gets its key in the config push, sealed to that device, and the companion
//! installs it on the flight controller. A vehicle with none gets it as MAVLink SETUP_SIGNING over
//! its route, in the clear on that link; the preview names which way each vehicle goes. A key goes
//! in the clear only over a cable or this machine's loopback, unless an admin acknowledges the
//! vehicle by sysid when starting the run (spec A-16). That acknowledgement, the link and its
//! endpoint are audited.
//!
//! An enforced vehicle whose key is missing or unreadable stays in the table the links use, as
//! [`VehicleSigning::KeyMissing`]: every frame from it is dropped and an alert stands. Enforcement
//! never fails open.
//!
//! Where a vehicle stands is [`next_stage`] over what the GCS recorded and what the links saw.
//! Staging, enforcing, relaxing and rotating are run steps (`crate::run`), each behind its
//! appendix B site, which refuses a vehicle that is armed or whose armed state is unknown. A
//! rotation that could not reach the vehicle resumes on its own once the vehicle can be seen
//! disarmed; until then `SigningRotateResume` defers it.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ops_api::{
    GuardDecision, GuardScope, GuardSite, LinkEndpoint, LinkId, SigningKey, SigningObservation,
    SigningObservations, SigningTable, Sysid, SysidSet, VehicleKeys, VehicleSigning, VersionedKey,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{Actor, BoxFuture, EventKind, Role, record_audit};
use simi_secrets::Secret;
use simi_store::rusqlite::{self, OptionalExtension, params};
use simi_store::{Durability, Store};
use simi_wire::config_digest::MAVLINK_SECRET_PREFIX;
use tokio::sync::watch;
use utoipa::ToSchema;

use crate::approval::actor_name;
use crate::desired::OwnedSigning;
use crate::error::RunError;
use crate::fan_out::push_and_wait;
use crate::push::{AiSource, ConfigState, now_ms};
use crate::run::{Exclusion, Planned, StepOutcome, Target, Verdict};
use crate::{Profiles, SiteProfileId, VehicleConfigs};

const STAGE: EventKind = EventKind::setting("fleet.signing.stage");
const ENFORCE: EventKind = EventKind::setting("fleet.signing.enforce");
const RELAX: EventKind = EventKind::setting("fleet.signing.relax");
const ROTATE: EventKind = EventKind::setting("fleet.signing.rotate");
const RESUME: EventKind = EventKind::setting("fleet.signing.rotate_resume");
const KEY_OVER_LINK: EventKind = EventKind::setting("fleet.signing.key_over_link");

/// Alert detail codes this area raises (spec OPS-11).
pub const ALERT_KEY_MISSING: &str = "signing_key_missing";
pub const ALERT_ROTATION_NEEDS_ACK: &str = "signing_rotation_needs_acknowledgement";

/// Where a vehicle stands with signing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// No key, or the vehicle was never given the newest one and does not sign with it.
    Unsigned,
    /// The vehicle was given the newest key; its autopilot does not sign with it yet.
    KeyDelivered,
    /// Its autopilot signs with the newest key and the GCS verified it.
    FcSigning,
    /// `FcSigning`, and the GCS drops its unsigned and badly signed frames.
    Enforced,
}

/// What [`next_stage`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningState {
    /// The newest key's version. `None`: the vehicle has no key.
    pub key_version: Option<u32>,
    /// The newest key version the vehicle was given.
    pub delivered_version: Option<u32>,
    /// The key version its autopilot last signed a verified frame with.
    pub signed_with: Option<u32>,
    pub enforce: bool,
}

/// The vehicle's stage. Signing with the newest key counts even when the GCS has no record of
/// giving it, since the frames prove the vehicle holds it.
pub fn next_stage(state: SigningState) -> Stage {
    let Some(key) = state.key_version else {
        return Stage::Unsigned;
    };
    if state.signed_with == Some(key) {
        if state.enforce {
            Stage::Enforced
        } else {
            Stage::FcSigning
        }
    } else if state.delivered_version == Some(key) {
        Stage::KeyDelivered
    } else {
        Stage::Unsigned
    }
}

/// How a vehicle gets its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// In the config push, sealed to the paired companion.
    Companion,
    /// As MAVLink SETUP_SIGNING over the vehicle's route, in the clear on that link.
    Link,
}

impl Delivery {
    fn as_str(self) -> &'static str {
        match self {
            Delivery::Companion => "companion",
            Delivery::Link => "link",
        }
    }
}

/// What a signing run does to each vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SigningAction {
    /// Gives the vehicle its key and waits until its autopilot signs with it.
    Stage,
    /// Drops the vehicle's unsigned and badly signed frames on every link.
    Enforce,
    /// Stops dropping them.
    Relax,
    /// Gives the vehicle a new key and moves it over. The old key stays accepted for a day after
    /// the vehicle moves, for a second unit that still holds it.
    Rotate,
    /// `Rotate` for a key that leaked: once the vehicle moves, the old key is dropped at once.
    RotateCompromised,
}

impl SigningAction {
    fn site(self) -> GuardSite {
        match self {
            SigningAction::Stage => GuardSite::SigningStage,
            SigningAction::Enforce => GuardSite::SigningEnforce,
            SigningAction::Relax => GuardSite::SigningRelax,
            SigningAction::Rotate | SigningAction::RotateCompromised => GuardSite::SigningRotate,
        }
    }

    /// The step gives the vehicle a key.
    fn sends_key(self) -> bool {
        matches!(
            self,
            SigningAction::Stage | SigningAction::Rotate | SigningAction::RotateCompromised
        )
    }
}

/// The vehicles a signing run covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SigningTarget<'a> {
    /// Every vehicle at the site (FLT-24).
    Site(&'a SiteProfileId),
    /// One vehicle (FLT-23).
    Vehicle(u8),
}

/// The link a vehicle's route runs on now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningRoute {
    pub link: LinkId,
    pub endpoint: LinkEndpoint,
}

/// The links as signing uses them. The app answers from `ops-link`.
pub trait SigningLinks: Send + Sync + 'static {
    /// Replaces the signing table every link uses.
    fn set_signing(&self, table: SigningTable) -> BoxFuture<'_, Result<(), LinkRefused>>;
    fn observations(&self) -> watch::Receiver<SigningObservations>;
    /// Where a SETUP_SIGNING to the vehicle would go now. `None` without a route.
    fn route(&self, sysid: Sysid) -> BoxFuture<'_, Option<SigningRoute>>;
    /// Sends SETUP_SIGNING with `key` to the vehicle's autopilot over its route, refused when the
    /// route no longer runs on `via`.
    fn setup_signing(
        &self,
        sysid: Sysid,
        key: VersionedKey,
        via: LinkId,
    ) -> BoxFuture<'_, Result<(), LinkRefused>>;
    /// Every link stops accepting the vehicle's keys of version `version` and older, apart from
    /// its current and pending key.
    fn retire(&self, sysid: Sysid, version: u32) -> BoxFuture<'_, Result<(), LinkRefused>>;
}

/// The links refused or could not carry the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkRefused;

#[derive(Debug, Clone, Copy)]
pub struct SigningTiming {
    /// How long a step waits for the autopilot to sign with a key it was given.
    pub fc_within: Duration,
    /// How often deferred rotations are looked at again.
    pub resume_every: Duration,
}

impl Default for SigningTiming {
    fn default() -> Self {
        SigningTiming {
            fc_within: Duration::from_secs(60),
            resume_every: Duration::from_secs(10),
        }
    }
}

/// One vehicle's `vehicle_signing` row.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    key_version: u32,
    previous_version: Option<u32>,
    delivered_version: Option<u32>,
    enforce: bool,
    delivery: Delivery,
    rotated_by: Option<String>,
    /// The rotation's run acknowledged that the key may cross a network link in the clear, so a
    /// deferred resume may send it there too.
    link_ack: bool,
    /// The rotation drops the old key once the vehicle moves, not a day later.
    compromised: bool,
}

impl Record {
    fn rotating(&self) -> bool {
        self.previous_version.is_some()
    }
}

/// The secret reference of a vehicle's key. The only one its push may carry.
pub(crate) fn key_reference(sysid: Sysid) -> String {
    format!("{MAVLINK_SECRET_PREFIX}vehicle-{}", sysid.get())
}

fn previous_reference(sysid: Sysid) -> String {
    format!("{}.previous", key_reference(sysid))
}

/// The signing a vehicle whose key goes by its companion carries in its config.
pub(crate) async fn owned_signing(
    store: &Store,
    sysid: Sysid,
) -> Result<Option<OwnedSigning>, crate::ConfigPushError> {
    let record = load_record::<crate::ConfigPushError>(store, sysid).await?;
    Ok(record
        .filter(|record| record.delivery == Delivery::Companion)
        .map(|record| OwnedSigning {
            reference: key_reference(sysid),
            version: record.key_version,
        }))
}

/// One vehicle's signing as `GET /vehicles/{sysid}/link-signing` shows it. Never a key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SigningView {
    pub sysid: u8,
    pub stage: Stage,
    pub key_version: Option<u32>,
    /// A rotation waits for the vehicle to sign with `key_version`.
    pub rotating: bool,
    pub enforce: bool,
    /// The vehicle enforces signing and its key is missing or unreadable: the links drop every
    /// frame from it.
    pub key_missing: bool,
    pub delivery: Option<Delivery>,
    /// The key version its autopilot last signed with.
    pub signed_with: Option<u32>,
    pub verified: u64,
    pub unsigned: u64,
    pub bad_signature: u64,
    pub replay: u64,
    pub beacon_rejected: u64,
    /// Admins change signing; operators read it.
    pub can_edit: bool,
}

/// Signing records, the table the links use, and the signing steps. Cheap to clone.
#[derive(Clone)]
pub struct VehicleSignings {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    profiles: Profiles,
    configs: VehicleConfigs,
    links: Arc<dyn SigningLinks>,
    timing: SigningTiming,
    /// Vehicles a signing step or a resume is changing. One at a time per vehicle.
    busy: Mutex<HashSet<u8>>,
    /// The standing alerts, as last judged.
    alerts: Mutex<Alerts>,
}

#[derive(Default)]
struct Alerts {
    key_missing: Vec<Sysid>,
    needs_ack: Vec<Sysid>,
}

impl VehicleSignings {
    /// Gives the links the stored table, then keeps promoting finished rotations and resuming
    /// deferred ones in the background. `store` must have `MIGRATIONS` applied.
    pub async fn open(
        store: Store,
        profiles: Profiles,
        configs: VehicleConfigs,
        links: Arc<dyn SigningLinks>,
        timing: SigningTiming,
    ) -> Result<VehicleSignings, RunError> {
        let signings = VehicleSignings {
            inner: Arc::new(Inner {
                store,
                profiles,
                configs,
                links,
                timing,
                busy: Mutex::new(HashSet::new()),
                alerts: Mutex::new(Alerts::default()),
            }),
        };
        signings.publish().await?;
        let weak = Arc::downgrade(&signings.inner);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(timing.resume_every);
            loop {
                ticks.tick().await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                VehicleSignings { inner }.maintain().await;
            }
        });
        Ok(signings)
    }

    pub fn routes(&self) -> simi_http::Routes {
        crate::routes::signing_routes(self.clone())
    }

    /// The signing alerts that stand now, by sysid: [`ALERT_KEY_MISSING`] and
    /// [`ALERT_ROTATION_NEEDS_ACK`]. Never blocks.
    pub fn standing_alerts(&self) -> Vec<(Sysid, &'static str)> {
        let alerts = self
            .inner
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let missing = alerts.key_missing.iter().map(|s| (*s, ALERT_KEY_MISSING));
        let ack = alerts
            .needs_ack
            .iter()
            .map(|s| (*s, ALERT_ROTATION_NEEDS_ACK));
        missing.chain(ack).collect()
    }

    /// Refused with `unknown_vehicle` for a sysid signing knows no vehicle by: not registered,
    /// heard on no link, named by no site profile, and with no signing record. A vehicle without
    /// a companion is signed over its link unregistered, so registration alone is too narrow.
    pub async fn view(&self, actor: &Actor, sysid: Sysid) -> Result<SigningView, RunError> {
        let record = load_record::<RunError>(&self.inner.store, sysid).await?;
        let known = record.is_some()
            || self.inner.configs.registered(sysid)
            || self
                .inner
                .links
                .observations()
                .borrow()
                .contains_key(&sysid)
            || self
                .inner
                .profiles
                .site_profiles()
                .await?
                .iter()
                .any(|site| site.vehicles.contains(&sysid.get()));
        if !known {
            return Err(RunError::UnknownVehicle);
        }
        let seen = self.observation(sysid);
        let key_missing = match &record {
            Some(record) if record.enforce => {
                self.key(sysid, &key_reference(sysid)).await.is_none()
            }
            _ => false,
        };
        Ok(SigningView {
            sysid: sysid.get(),
            stage: stage_of(record.as_ref(), &seen),
            key_version: record.as_ref().map(|r| r.key_version),
            rotating: record.as_ref().is_some_and(Record::rotating),
            enforce: record.as_ref().is_some_and(|r| r.enforce),
            key_missing,
            delivery: record.as_ref().map(|r| r.delivery),
            signed_with: seen.signed_with.map(|(version, _)| version),
            verified: seen.counts.verified,
            unsigned: seen.counts.unsigned,
            bad_signature: seen.counts.bad_signature,
            replay: seen.counts.replay,
            beacon_rejected: seen.counts.beacon_rejected,
            can_edit: crate::approval::is_admin(actor),
        })
    }

    /// Each vehicle the target names, by sysid, with the stage of each included one.
    pub(crate) async fn survey(
        &self,
        action: SigningAction,
        target: SigningTarget<'_>,
    ) -> Result<Vec<(Target, Option<String>)>, RunError> {
        let mut sysids = match target {
            SigningTarget::Site(site_profile) => {
                self.inner
                    .profiles
                    .site_profile(site_profile)
                    .await?
                    .vehicles
            }
            SigningTarget::Vehicle(sysid) => {
                vec![Sysid::new(sysid).ok_or(RunError::InvalidSysid)?.get()]
            }
        };
        sysids.sort_unstable();
        let mut surveyed = Vec::with_capacity(sysids.len());
        for sysid in sysids.into_iter().filter_map(Sysid::new) {
            let record = load_record::<RunError>(&self.inner.store, sysid).await?;
            let stage = stage_of(record.as_ref(), &self.observation(sysid));
            let paired = self.inner.configs.vehicle_name(sysid).await;
            let delivery = match &record {
                Some(record) => record.delivery,
                None if paired.is_some() => Delivery::Companion,
                None => Delivery::Link,
            };
            let excluded = self
                .blocked(action.site(), sysid)
                .map(guard_exclusion)
                .or_else(|| precondition(action, record.as_ref(), stage));
            let verdict = match excluded {
                Some(reason) => Verdict::Excluded { reason },
                None => Verdict::Included,
            };
            let sends_key = action.sends_key() && delivery == Delivery::Link;
            let needs_plaintext_ack = sends_key
                && matches!(verdict, Verdict::Included)
                && self
                    .inner
                    .links
                    .route(sysid)
                    .await
                    .is_some_and(|route| !route.endpoint.is_direct());
            // What the start compares against a fresh survey: a vehicle whose stage or key
            // delivery moved since the preview is a stale plan.
            let token = matches!(verdict, Verdict::Included)
                .then(|| format!("{stage:?}:{delivery:?}:{needs_plaintext_ack}"));
            surveyed.push((
                Target {
                    sysid: sysid.get(),
                    name: paired,
                    verdict,
                    changed: Vec::new(),
                    delivery: Some(delivery),
                    needs_plaintext_ack,
                    link_change_may_disconnect: false,
                },
                token,
            ));
        }
        Ok(surveyed)
    }

    /// One vehicle's step of a signing run. `acknowledged`: the run's admin let this vehicle's
    /// key cross a network link in the clear.
    pub(crate) async fn step(
        &self,
        actor: &Actor,
        action: SigningAction,
        planned: &Planned,
        acknowledged: bool,
    ) -> StepOutcome {
        let sysid = planned.sysid;
        let Some(_busy) = self.claim(sysid) else {
            return failed("signing_in_flight");
        };
        if let Some(reason) = self.blocked(action.site(), sysid) {
            return failed(&format!("vehicle_{}", reason_code(reason)));
        }
        let outcome = match action {
            SigningAction::Stage => self.stage(actor, sysid, acknowledged).await,
            SigningAction::Enforce => self.set_enforce(actor, sysid, true).await,
            SigningAction::Relax => self.set_enforce(actor, sysid, false).await,
            SigningAction::Rotate => self.rotate(actor, sysid, acknowledged, false).await,
            SigningAction::RotateCompromised => self.rotate(actor, sysid, acknowledged, true).await,
        };
        outcome.unwrap_or_else(failed)
    }

    async fn stage(
        &self,
        actor: &Actor,
        sysid: Sysid,
        acknowledged: bool,
    ) -> Result<StepOutcome, &'static str> {
        let record = match self.record(sysid).await? {
            Some(record) => record,
            None => {
                let delivery = if self.inner.configs.vehicle_name(sysid).await.is_some() {
                    Delivery::Companion
                } else {
                    Delivery::Link
                };
                let version = self.new_key(sysid, false).await?;
                let record = Record {
                    key_version: version,
                    previous_version: None,
                    delivered_version: None,
                    enforce: false,
                    delivery,
                    rotated_by: None,
                    link_ack: false,
                    compromised: false,
                };
                self.save(actor, sysid, &record, STAGE).await?;
                record
            }
        };
        if stage_of(Some(&record), &self.observation(sysid)) >= Stage::FcSigning {
            return Ok(StepOutcome::Succeeded);
        }
        // A vehicle new to the table would be held by A-16 until its autopilot is verified, which
        // it cannot be before it has the key. So the link key goes first, unsigned.
        if record.delivery == Delivery::Link {
            self.deliver(actor, sysid, &record, acknowledged).await?;
            self.publish().await.map_err(|_| "internal_error")?;
        } else {
            self.publish().await.map_err(|_| "internal_error")?;
            self.deliver(actor, sysid, &record, acknowledged).await?;
        }
        self.wait_signing(sysid, record.key_version).await
    }

    async fn set_enforce(
        &self,
        actor: &Actor,
        sysid: Sysid,
        enforce: bool,
    ) -> Result<StepOutcome, &'static str> {
        let mut record = self.record(sysid).await?.ok_or("signing_not_staged")?;
        if enforce {
            let stage = stage_of(Some(&record), &self.observation(sysid));
            if let Some(refused) = precondition(SigningAction::Enforce, Some(&record), stage)
                .filter(|reason| *reason != Exclusion::AlreadyEnforced)
            {
                return Err(exclusion_code(refused));
            }
        }
        if record.enforce != enforce {
            record.enforce = enforce;
            self.save(actor, sysid, &record, if enforce { ENFORCE } else { RELAX })
                .await?;
            self.publish().await.map_err(|_| "internal_error")?;
        }
        Ok(StepOutcome::Succeeded)
    }

    async fn rotate(
        &self,
        actor: &Actor,
        sysid: Sysid,
        acknowledged: bool,
        compromised: bool,
    ) -> Result<StepOutcome, &'static str> {
        let mut record = self.record(sysid).await?.ok_or("signing_not_staged")?;
        let stage = stage_of(Some(&record), &self.observation(sysid));
        if let Some(refused) = precondition(SigningAction::Rotate, Some(&record), stage) {
            return Err(exclusion_code(refused));
        }
        let previous = record.key_version;
        record.key_version = self.new_key(sysid, true).await?;
        record.previous_version = Some(previous);
        record.rotated_by = Some(actor_name(actor));
        record.link_ack = acknowledged;
        record.compromised = compromised;
        self.save(actor, sysid, &record, ROTATE).await?;
        self.publish().await.map_err(|_| "internal_error")?;
        self.deliver(actor, sysid, &record, acknowledged).await?;
        self.wait_signing(sysid, record.key_version).await
    }

    /// Gives the vehicle its newest key and records that it was given. Over a link the key goes
    /// in the clear, so only over a cable or loopback unless `acknowledged`.
    async fn deliver(
        &self,
        actor: &Actor,
        sysid: Sysid,
        record: &Record,
        acknowledged: bool,
    ) -> Result<(), &'static str> {
        match record.delivery {
            Delivery::Companion => {
                let candidate = self
                    .inner
                    .configs
                    .candidate(sysid, AiSource::Assigned)
                    .await
                    .map_err(|_| "agent_unreachable")?;
                // In sync: the companion already holds this key.
                if !matches!(candidate.state, ConfigState::InSync) {
                    let token = candidate.token.ok_or("config_not_pushable")?;
                    match push_and_wait(&self.inner.configs, actor, sysid, token)
                        .await
                        .0
                    {
                        StepOutcome::Succeeded => {}
                        _ => return Err("config_push_failed"),
                    }
                }
            }
            Delivery::Link => {
                let key = self
                    .key(sysid, &key_reference(sysid))
                    .await
                    .ok_or("signing_key_unavailable")?;
                let route = self.inner.links.route(sysid).await.ok_or("link_refused")?;
                let direct = route.endpoint.is_direct();
                if !direct && !acknowledged {
                    return Err("plaintext_key_not_acknowledged");
                }
                let version = key.version;
                self.inner
                    .links
                    .setup_signing(sysid, key, route.link)
                    .await
                    .map_err(|LinkRefused| "link_refused")?;
                let actor = actor.clone();
                let audited = self
                    .inner
                    .store
                    .write(Durability::Critical, move |tx| {
                        record_audit(
                            tx,
                            &actor,
                            KEY_OVER_LINK,
                            &format!("/api/fleet/v1/vehicles/{}/link-signing", sysid.get()),
                            &json!({
                                "sysid": sysid.get(),
                                "key_version": version,
                                "link": route_json(Some(&route)),
                                "direct": direct,
                                "acknowledged": acknowledged,
                            }),
                        )?;
                        Ok::<_, RunError>(())
                    })
                    .await;
                if audited.is_err() {
                    tracing::error!(sysid = sysid.get(), "key sent over a link, audit not saved");
                }
            }
        }
        let version = record.key_version;
        self.inner
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "UPDATE vehicle_signing SET delivered_version = ?1, updated_at = ?2 \
                     WHERE sysid = ?3",
                    params![version, now_ms(), sysid.get()],
                )?;
                Ok::<_, RunError>(())
            })
            .await
            .map_err(|_| "internal_error")
    }

    /// Waits until the vehicle's autopilot signs with `version`.
    async fn wait_signing(&self, sysid: Sysid, version: u32) -> Result<StepOutcome, &'static str> {
        let mut seen = self.inner.links.observations();
        let signing = tokio::time::timeout(
            self.inner.timing.fc_within,
            seen.wait_for(|seen| {
                seen.get(&sysid)
                    .and_then(|seen| seen.signed_with)
                    .is_some_and(|(signed, _)| signed == version)
            }),
        )
        .await
        .is_ok_and(|seen| seen.is_ok());
        if !signing {
            return Err("fc_not_signing");
        }
        self.promote(sysid).await;
        self.publish().await.map_err(|_| "internal_error")?;
        Ok(StepOutcome::Succeeded)
    }

    /// Ends a rotation whose new key the vehicle signs with. A compromised rotation drops the old
    /// key on every link now.
    async fn promote(&self, sysid: Sysid) {
        let promoted = self
            .inner
            .store
            .write(Durability::Critical, move |tx| {
                let ending: Option<(Option<u32>, bool)> = tx
                    .query_row(
                        "SELECT previous_version, compromised FROM vehicle_signing                          WHERE sysid = ?1",
                        params![sysid.get()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let ended = tx.execute(
                    "UPDATE vehicle_signing SET previous_version = NULL, rotated_by = NULL,                      link_ack = 0, compromised = 0, updated_at = ?1                      WHERE sysid = ?2 AND previous_version IS NOT NULL",
                    params![now_ms(), sysid.get()],
                )?;
                let retire = match ending {
                    Some((previous, true)) if ended == 1 => previous,
                    _ => None,
                };
                Ok::<_, RunError>(retire)
            })
            .await;
        let Ok(retire) = promoted else {
            tracing::error!(sysid = sysid.get(), "signing promotion not saved");
            return;
        };
        let secrets = self.inner.profiles.secrets();
        let removed = secrets.lock().await.remove(&[previous_reference(sysid)]);
        if removed.is_err() {
            tracing::error!(sysid = sysid.get(), "replaced signing key not removed");
        }
        // The links retire a key only once it is neither current nor pending.
        if let Some(previous) = retire {
            let retired = match self.publish().await {
                Ok(()) => self.inner.links.retire(sysid, previous).await.is_ok(),
                Err(_) => false,
            };
            if !retired {
                tracing::error!(sysid = sysid.get(), "compromised signing key not retired");
            }
        }
    }

    /// Promotes rotations the vehicles finished and resumes the ones that never reached the
    /// vehicle, each behind `SigningRotateResume`.
    async fn maintain(&self) {
        let Ok(records) = load_records(&self.inner.store).await else {
            return;
        };
        let mut changed = false;
        let mut needs_ack = Vec::new();
        for (sysid, record) in records {
            let Some(sysid) = Sysid::new(sysid) else {
                continue;
            };
            if !record.rotating() {
                continue;
            }
            if self.observation(sysid).signed_with.map(|(v, _)| v) == Some(record.key_version) {
                self.promote(sysid).await;
                changed = true;
                continue;
            }
            if record.delivered_version == Some(record.key_version) {
                continue;
            }
            if self
                .blocked(GuardSite::SigningRotateResume, sysid)
                .is_some()
            {
                tracing::debug!(sysid = sysid.get(), "signing rotation deferred");
                continue;
            }
            if record.delivery == Delivery::Link && !record.link_ack {
                let direct = self
                    .inner
                    .links
                    .route(sysid)
                    .await
                    .is_some_and(|route| route.endpoint.is_direct());
                if !direct {
                    tracing::warn!(
                        sysid = sysid.get(),
                        "signing rotation waits: its key would cross a network link in the clear"
                    );
                    needs_ack.push(sysid);
                    continue;
                }
            }
            let Some(_busy) = self.claim(sysid) else {
                continue;
            };
            let actor = Actor::User {
                id: 0,
                username: record
                    .rotated_by
                    .clone()
                    .unwrap_or_else(|| "signing".to_owned()),
                role: Role::Admin,
            };
            match self.deliver(&actor, sysid, &record, record.link_ack).await {
                Ok(()) => {
                    tracing::info!(sysid = sysid.get(), "signing rotation resumed");
                    let audited = self.audit(&actor, sysid, &record, RESUME).await;
                    if let Err(error) = audited {
                        tracing::warn!(error, sysid = sysid.get(), "resume not audited");
                    }
                }
                Err(code) => {
                    tracing::warn!(code, sysid = sysid.get(), "signing rotation resume failed");
                }
            }
        }
        self.inner
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .needs_ack = needs_ack;
        if changed && let Err(error) = self.publish().await {
            tracing::error!(%error, "signing table not given to the links");
        }
    }

    /// Builds the table every link uses from the records and keys, and gives it to the links.
    async fn publish(&self) -> Result<(), RunError> {
        let seen = self.inner.links.observations().borrow().clone();
        let (table, key_missing) =
            build_table(&self.inner.store, &self.inner.profiles, &seen).await?;
        self.inner
            .alerts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .key_missing = key_missing;
        self.inner
            .links
            .set_signing(table)
            .await
            .map_err(|LinkRefused| RunError::Internal)
    }

    /// A fresh random key as the vehicle's newest, the one it replaces kept as `.previous` when
    /// `keep_previous`. Returns the new key's version.
    async fn new_key(&self, sysid: Sysid, keep_previous: bool) -> Result<u32, &'static str> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| "internal_error")?;
        let value = Secret::new(hex::encode(bytes));
        let secrets = self.inner.profiles.secrets();
        let mut file = secrets.lock().await;
        let now = now_ms();
        if keep_previous {
            let current = file
                .get(&key_reference(sysid))
                .ok_or("signing_key_unavailable")?;
            file.set(&previous_reference(sysid), &current, now)
                .map_err(|_| "internal_error")?;
        }
        let info = file
            .set(&key_reference(sysid), &value, now)
            .map_err(|_| "internal_error")?;
        Ok(info.version)
    }

    async fn key(&self, sysid: Sysid, reference: &str) -> Option<VersionedKey> {
        read_key(&self.inner.store, &self.inner.profiles, sysid, reference).await
    }

    async fn record(&self, sysid: Sysid) -> Result<Option<Record>, &'static str> {
        load_record::<RunError>(&self.inner.store, sysid)
            .await
            .map_err(|_| "internal_error")
    }

    async fn save(
        &self,
        actor: &Actor,
        sysid: Sysid,
        record: &Record,
        kind: EventKind,
    ) -> Result<(), &'static str> {
        let saved = record.clone();
        let actor = actor.clone();
        let route = self.inner.links.route(sysid).await;
        self.inner
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "INSERT INTO vehicle_signing (sysid, key_version, previous_version, \
                     delivered_version, enforce, delivery, rotated_by, link_ack, compromised, \
                     updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
                     ON CONFLICT (sysid) DO UPDATE SET key_version = ?2, previous_version = ?3, \
                     delivered_version = ?4, enforce = ?5, delivery = ?6, rotated_by = ?7, \
                     link_ack = ?8, compromised = ?9, updated_at = ?10",
                    params![
                        sysid.get(),
                        saved.key_version,
                        saved.previous_version,
                        saved.delivered_version,
                        saved.enforce,
                        saved.delivery.as_str(),
                        saved.rotated_by,
                        saved.link_ack,
                        saved.compromised,
                        now_ms(),
                    ],
                )?;
                audit_row(tx, &actor, sysid, &saved, kind, route.as_ref())?;
                Ok::<_, RunError>(())
            })
            .await
            .map_err(|_| "internal_error")
    }

    async fn audit(
        &self,
        actor: &Actor,
        sysid: Sysid,
        record: &Record,
        kind: EventKind,
    ) -> Result<(), &'static str> {
        let (actor, record) = (actor.clone(), record.clone());
        let route = self.inner.links.route(sysid).await;
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                audit_row(tx, &actor, sysid, &record, kind, route.as_ref())?;
                Ok::<_, RunError>(())
            })
            .await
            .map_err(|_| "internal_error")
    }

    fn observation(&self, sysid: Sysid) -> SigningObservation {
        self.inner
            .links
            .observations()
            .borrow()
            .get(&sysid)
            .copied()
            .unwrap_or_default()
    }

    fn blocked(&self, site: GuardSite, sysid: Sysid) -> Option<ops_api::BlockReason> {
        let scope = GuardScope::Vehicles(SysidSet::one(sysid));
        match self.inner.configs.guard().check(site, &scope) {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => blockers.first().map(|b| b.reason),
        }
    }

    fn claim(&self, sysid: Sysid) -> Option<Busy> {
        let mut busy = self
            .inner
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        busy.insert(sysid.get()).then(|| Busy {
            inner: Arc::clone(&self.inner),
            sysid: sysid.get(),
        })
    }
}

/// A vehicle a signing step or resume is changing. Dropping it frees the vehicle.
struct Busy {
    inner: Arc<Inner>,
    sysid: u8,
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.inner
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.sysid);
    }
}

fn stage_of(record: Option<&Record>, seen: &SigningObservation) -> Stage {
    next_stage(SigningState {
        key_version: record.map(|r| r.key_version),
        delivered_version: record.and_then(|r| r.delivered_version),
        signed_with: seen.signed_with.map(|(version, _)| version),
        enforce: record.is_some_and(|r| r.enforce),
    })
}

/// Why `action` does not apply to a vehicle at `stage`, apart from appendix B.
fn precondition(action: SigningAction, record: Option<&Record>, stage: Stage) -> Option<Exclusion> {
    let rotating = record.is_some_and(Record::rotating);
    match action {
        SigningAction::Stage if stage >= Stage::FcSigning => Some(Exclusion::AlreadySigning),
        SigningAction::Stage => None,
        SigningAction::Enforce if stage == Stage::Enforced => Some(Exclusion::AlreadyEnforced),
        SigningAction::Enforce | SigningAction::Rotate | SigningAction::RotateCompromised
            if rotating =>
        {
            Some(Exclusion::RotationInProgress)
        }
        SigningAction::Enforce | SigningAction::Rotate | SigningAction::RotateCompromised
            if stage < Stage::FcSigning =>
        {
            Some(Exclusion::StageNotReady)
        }
        SigningAction::Enforce | SigningAction::Rotate | SigningAction::RotateCompromised => None,
        SigningAction::Relax if record.is_some_and(|r| r.enforce) => None,
        SigningAction::Relax => Some(Exclusion::NotEnforced),
    }
}

fn exclusion_code(reason: Exclusion) -> &'static str {
    match reason {
        Exclusion::RotationInProgress => "signing_rotation_in_progress",
        Exclusion::StageNotReady => "signing_stage_not_ready",
        Exclusion::NotEnforced => "signing_not_enforced",
        _ => "signing_not_applicable",
    }
}

fn guard_exclusion(reason: ops_api::BlockReason) -> Exclusion {
    match reason {
        ops_api::BlockReason::Armed => Exclusion::Armed,
        ops_api::BlockReason::ArmedUnknown => Exclusion::ArmedUnknown,
        ops_api::BlockReason::Stale => Exclusion::Stale,
        ops_api::BlockReason::LinkLost => Exclusion::LinkLost,
    }
}

fn reason_code(reason: ops_api::BlockReason) -> &'static str {
    reason.as_str()
}

fn failed(code: &str) -> StepOutcome {
    StepOutcome::Failed {
        code: code.to_owned(),
    }
}

fn audit_row(
    tx: &rusqlite::Transaction<'_>,
    actor: &Actor,
    sysid: Sysid,
    record: &Record,
    kind: EventKind,
    route: Option<&SigningRoute>,
) -> rusqlite::Result<()> {
    record_audit(
        tx,
        actor,
        kind,
        &format!("/api/fleet/v1/vehicles/{}/link-signing", sysid.get()),
        &json!({
            "sysid": sysid.get(),
            "key_version": record.key_version,
            "enforce": record.enforce,
            "delivery": record.delivery,
            "compromised": record.compromised,
            "link": route_json(route),
        }),
    )
}

/// The vehicle's route as audit rows record it. `null` without a route.
fn route_json(route: Option<&SigningRoute>) -> serde_json::Value {
    let Some(route) = route else {
        return serde_json::Value::Null;
    };
    let endpoint = match &route.endpoint {
        LinkEndpoint::Serial { device, baud } => {
            json!({ "transport": "serial", "device": device.as_str(), "baud": baud.get() })
        }
        LinkEndpoint::UdpListen { bind } => {
            json!({ "transport": "udp_listen", "bind": bind.to_string() })
        }
        LinkEndpoint::UdpClient { host, port } => {
            json!({ "transport": "udp_client", "host": host.as_str(), "port": port.get() })
        }
        LinkEndpoint::TcpClient { host, port } => {
            json!({ "transport": "tcp_client", "host": host.as_str(), "port": port.get() })
        }
    };
    json!({ "link_id": route.link.get(), "endpoint": endpoint })
}

/// The table the links start with, from the records and keys alone: built before any link opens
/// so none runs before enforcement applies. `store` must have `MIGRATIONS` applied.
pub async fn signing_table(store: &Store, profiles: &Profiles) -> Result<SigningTable, RunError> {
    let (table, _) = build_table(store, profiles, &SigningObservations::new()).await?;
    Ok(table)
}

/// The table from the records and keys, and the enforced vehicles whose key is missing. A
/// vehicle the links saw sign with one of its keys requires signed beacons from then on.
async fn build_table(
    store: &Store,
    profiles: &Profiles,
    seen: &SigningObservations,
) -> Result<(SigningTable, Vec<Sysid>), RunError> {
    let records = load_records(store).await?;
    let mut table = SigningTable::new();
    let mut key_missing = Vec::new();
    for (sysid, record) in records {
        let Some(sysid) = Sysid::new(sysid) else {
            continue;
        };
        let Some(newest) = read_key(store, profiles, sysid, &key_reference(sysid)).await else {
            tracing::error!(
                sysid = sysid.get(),
                "signing key missing from the secrets file"
            );
            if record.enforce {
                table.insert(sysid, VehicleSigning::KeyMissing);
                key_missing.push(sysid);
            }
            continue;
        };
        let previous = match record.previous_version {
            Some(_) => read_key(store, profiles, sysid, &previous_reference(sysid)).await,
            None => None,
        };
        let (current, pending) = match previous {
            Some(previous) => (previous, Some(newest)),
            None => (newest, None),
        };
        let signed_with = seen
            .get(&sysid)
            .and_then(|seen| seen.signed_with)
            .map(|(version, _)| version);
        let proven = signed_with.is_some_and(|version| {
            version == current.version || pending.as_ref().is_some_and(|p| p.version == version)
        });
        table.insert(
            sysid,
            VehicleSigning::Keys(VehicleKeys {
                current,
                pending,
                enforce_inbound: record.enforce,
                require_signed_beacon: record.enforce || proven,
            }),
        );
    }
    Ok((table, key_missing))
}

/// A key from the secrets file. `None` when it is missing or is not 32 hex bytes.
async fn read_key(
    store: &Store,
    profiles: &Profiles,
    sysid: Sysid,
    reference: &str,
) -> Option<VersionedKey> {
    let secrets = profiles.secrets();
    let (value, newest_version) = {
        let file = secrets.lock().await;
        let value = file.get(reference)?;
        (value, file.info(reference).map(|info| info.version))
    };
    let version = if reference == key_reference(sysid) {
        newest_version?
    } else {
        load_record::<RunError>(store, sysid)
            .await
            .ok()
            .flatten()?
            .previous_version?
    };
    let mut key = [0u8; 32];
    hex::decode_to_slice(value.expose(), &mut key).ok()?;
    Some(VersionedKey {
        key: SigningKey(key),
        version,
    })
}

async fn load_record<E>(store: &Store, sysid: Sysid) -> Result<Option<Record>, E>
where
    E: From<simi_store::StoreError> + From<rusqlite::Error> + Send + 'static,
{
    let id = sysid.get();
    store
        .read(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT key_version, previous_version, delivered_version, enforce, delivery, \
                     rotated_by, link_ack, compromised FROM vehicle_signing WHERE sysid = ?1",
                    [id],
                    record_row,
                )
                .optional()?)
        })
        .await
}

async fn load_records(store: &Store) -> Result<BTreeMap<u8, Record>, RunError> {
    store
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT key_version, previous_version, delivered_version, enforce, delivery, \
                 rotated_by, link_ack, compromised, sysid FROM vehicle_signing ORDER BY sysid",
            )?;
            let rows = statement
                .query_map([], |row| Ok((row.get::<_, u8>(8)?, record_row(row)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .await
}

fn record_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Record> {
    let delivery: String = row.get(4)?;
    Ok(Record {
        key_version: row.get(0)?,
        previous_version: row.get(1)?,
        delivered_version: row.get(2)?,
        enforce: row.get(3)?,
        delivery: if delivery == "companion" {
            Delivery::Companion
        } else {
            Delivery::Link
        },
        rotated_by: row.get(5)?,
        link_ack: row.get(6)?,
        compromised: row.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(
        key: Option<u32>,
        delivered: Option<u32>,
        signed: Option<u32>,
        enforce: bool,
    ) -> Stage {
        next_stage(SigningState {
            key_version: key,
            delivered_version: delivered,
            signed_with: signed,
            enforce,
        })
    }

    #[test]
    fn stages_follow_the_newest_key() {
        assert_eq!(state(None, None, None, false), Stage::Unsigned);
        assert_eq!(state(Some(1), None, None, false), Stage::Unsigned);
        assert_eq!(state(Some(1), Some(1), None, false), Stage::KeyDelivered);
        assert_eq!(state(Some(1), Some(1), Some(1), false), Stage::FcSigning);
        assert_eq!(state(Some(1), Some(1), Some(1), true), Stage::Enforced);
        assert_eq!(
            state(Some(1), None, Some(1), false),
            Stage::FcSigning,
            "frames signed with the key prove the vehicle holds it"
        );
        assert_eq!(
            state(Some(2), Some(1), Some(1), true),
            Stage::Unsigned,
            "a rotation not yet delivered"
        );
        assert_eq!(state(Some(2), Some(2), Some(1), true), Stage::KeyDelivered);
    }
}
