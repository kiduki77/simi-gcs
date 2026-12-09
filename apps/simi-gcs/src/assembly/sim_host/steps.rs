//! The attach steps, each with its undo. A failed step undoes itself and every step before it,
//! last first, and detaching undoes them all, so attach and detach share one table.

use std::future::Future;

use ops_api::{LinkAdminError, LinkControl, LinkEndpoint, LinkId, LinkOrigin, LinkRole, LinkSpec};
use ops_vehicle::SimRun;
use sim_api::{AttachRequest, AttachStep, AttachmentId, SlotPorts};
use simi_http::{Actor, ApiError};

use super::{Inner, SimHostError};

/// One attachment's steps.
pub(super) trait Steps: Send {
    fn run(&mut self, step: AttachStep) -> impl Future<Output = Result<(), ApiError>> + Send;

    /// Undoes what `run` did of `step`, if anything. What it cannot undo it logs and keeps in its
    /// progress, for a later detach to try again; a GCS that starts forgets every sim vehicle
    /// anyway.
    fn undo(&mut self, step: AttachStep) -> impl Future<Output = ()> + Send;
}

/// Takes every step in order. When one fails, undoes it and every step before it, last first.
pub(super) async fn attach(steps: &mut impl Steps) -> Result<(), (AttachStep, ApiError)> {
    for (index, step) in AttachStep::ALL.into_iter().enumerate() {
        if let Err(error) = steps.run(step).await {
            unwind(steps, &AttachStep::ALL[..=index]).await;
            return Err((step, error));
        }
    }
    Ok(())
}

pub(super) async fn unwind(steps: &mut impl Steps, taken: &[AttachStep]) {
    for step in taken.iter().rev() {
        steps.undo(*step).await;
    }
}

/// What the steps of one attachment did, so each undo knows what to undo.
#[derive(Debug, Clone, Default)]
pub(super) struct Progress {
    pub sysid: Option<ops_api::Sysid>,
    pub link: Option<LinkId>,
    pub paired: bool,
    pub camera: bool,
    pub video: bool,
    pub relay: bool,
    /// Whether the design is linked, once the vehicle shows.
    pub shown: Option<bool>,
}

impl Progress {
    /// Something the steps made is still there.
    pub fn residue(&self) -> bool {
        self.link.is_some() || self.paired || self.camera || self.video || self.relay
    }
}

/// The steps against this GCS's registry, links, fleet and media ports.
pub(super) struct GcsSteps<'a> {
    pub host: &'a Inner,
    pub id: &'a AttachmentId,
    pub request: &'a AttachRequest,
    pub studio: &'a str,
    pub actor: Actor,
    pub progress: Progress,
}

impl GcsSteps<'_> {
    fn ports(&self) -> SlotPorts {
        SlotPorts::of(self.request.slot).expect("the slot was checked before the steps")
    }

    fn sysid(&self) -> ops_api::Sysid {
        self.progress.sysid.expect("assigned by the first step")
    }

    async fn open_link(&mut self) -> Result<(), ApiError> {
        let sysid = self.sysid();
        let sim_pc = self.request.sim_pc_addr;
        let bind = self.host.link_bind(sim_pc, self.ports().mavlink)?;
        let spec = LinkSpec {
            endpoint: LinkEndpoint::UdpListen { bind },
            role: LinkRole::Primary,
            origin: LinkOrigin::Sim {
                sysid,
                // A listener on every interface takes the sim PC's datagrams alone.
                peer: (!sim_pc.to_canonical().is_loopback()).then_some(sim_pc),
            },
            signing: None,
        };
        // Before any frame arrives, so the vehicle shows with its run from the first one.
        let run = SimRun {
            studio: self.studio.to_owned(),
            run_id: self.request.run_id.clone(),
        };
        self.host.fleet.name_sim_run(sysid, Some(run));
        let link = self.host.manager.add_link(spec).await.map_err(|error| {
            tracing::warn!(?error, "sim link refused");
            self.host.fleet.name_sim_run(sysid, None);
            match error {
                LinkAdminError::EndpointInUse { .. } => {
                    SimHostError::PortInUse { port: bind.port() }
                }
                _ => SimHostError::LinkUnavailable,
            }
        })?;
        self.progress.link = Some(link);
        Ok(())
    }

    async fn pair_companion(&mut self) -> Result<(), ApiError> {
        let request = fleet_registry::EnrollRequest {
            device_id: self.request.companion.device_id.clone(),
            address: std::net::SocketAddr::new(self.request.sim_pc_addr, self.ports().companion)
                .to_string(),
            pairing_code: self.request.companion.pairing_code.clone(),
            sysid: Some(self.sysid().get()),
            name: Some(self.request.vehicle_name.clone()),
            hardware: None,
        };
        self.host
            .registry
            .enroll_sim(
                request,
                self.studio.to_owned(),
                self.request.run_id.clone(),
                self.host.pairing.as_ref(),
                self.actor.clone(),
            )
            .await?;
        self.progress.paired = true;
        Ok(())
    }

    fn video_address(&self) -> std::net::SocketAddr {
        std::net::SocketAddr::new(self.request.sim_pc_addr, self.ports().video)
    }
}

impl Steps for GcsSteps<'_> {
    async fn run(&mut self, step: AttachStep) -> Result<(), ApiError> {
        match step {
            AttachStep::AssignSysid => {
                self.progress.sysid = Some(self.host.assign_sysid(self.id)?);
            }
            AttachStep::OpenLink => self.open_link().await?,
            AttachStep::PairCompanion => self.pair_companion().await?,
            AttachStep::RegisterCamera => {
                let media = &self.host.media;
                media
                    .camera
                    .register(self.sysid(), &self.request.design_ref)
                    .await?;
                self.progress.camera = true;
            }
            AttachStep::StartVideo => {
                let address = self.video_address();
                self.host.media.video.start(self.sysid(), address).await?;
                self.progress.video = true;
            }
            AttachStep::RegisterRelayPath => {
                let address = self.video_address();
                self.host
                    .media
                    .relay
                    .register(self.sysid(), address)
                    .await?;
                self.progress.relay = true;
            }
            AttachStep::MarkOrigin => {
                let linked = self
                    .host
                    .registry
                    .show_sim(self.sysid(), &self.request.design_ref)
                    .await?;
                self.progress.shown = Some(linked);
            }
        }
        let sysid = self.sysid();
        if self.host.taken(sysid) {
            return Err(SimHostError::SysidTaken { sysid: sysid.get() }.into());
        }
        Ok(())
    }

    async fn undo(&mut self, step: AttachStep) {
        let Some(sysid) = self.progress.sysid else {
            return;
        };
        let media = &self.host.media;
        match step {
            AttachStep::AssignSysid => {
                if !self.progress.residue() {
                    self.progress.sysid = None;
                }
            }
            AttachStep::OpenLink => {
                if let Some(link) = self.progress.link.take() {
                    self.host.close_link(link, sysid).await;
                }
            }
            AttachStep::PairCompanion => {
                if self.progress.paired {
                    let device_id = &self.request.companion.device_id;
                    match self.host.registry.forget_sim(device_id).await {
                        Ok(_) => self.progress.paired = false,
                        Err(error) => {
                            tracing::error!(%error, sysid = sysid.get(), "sim vehicle row not forgotten");
                        }
                    }
                }
            }
            AttachStep::RegisterCamera => {
                if std::mem::take(&mut self.progress.camera) {
                    media.camera.unregister(sysid).await;
                }
            }
            AttachStep::StartVideo => {
                if std::mem::take(&mut self.progress.video) {
                    media.video.stop(sysid).await;
                }
            }
            AttachStep::RegisterRelayPath => {
                if std::mem::take(&mut self.progress.relay) {
                    media.relay.unregister(sysid).await;
                }
            }
            // Forgetting the row, two steps down, takes the shown vehicle with it.
            AttachStep::MarkOrigin => self.progress.shown = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Steps that log what they run and undo, failing at one.
    struct Logged {
        fail_at: Option<AttachStep>,
        log: Vec<String>,
    }

    impl Steps for Logged {
        async fn run(&mut self, step: AttachStep) -> Result<(), ApiError> {
            self.log.push(format!("run {}", step.as_str()));
            if self.fail_at == Some(step) {
                return Err(SimHostError::LinkUnavailable.into());
            }
            Ok(())
        }

        async fn undo(&mut self, step: AttachStep) {
            self.log.push(format!("undo {}", step.as_str()));
        }
    }

    #[tokio::test]
    async fn attach_rolls_back_on_step_failure() {
        for (index, failing) in AttachStep::ALL.into_iter().enumerate() {
            let mut steps = Logged {
                fail_at: Some(failing),
                log: Vec::new(),
            };
            let (step, _) = attach(&mut steps).await.unwrap_err();
            assert_eq!(step, failing);
            let taken = &AttachStep::ALL[..=index];
            let expected: Vec<String> = taken
                .iter()
                .map(|step| format!("run {}", step.as_str()))
                .chain(
                    taken
                        .iter()
                        .rev()
                        .map(|step| format!("undo {}", step.as_str())),
                )
                .collect();
            assert_eq!(steps.log, expected, "failing at {}", failing.as_str());
        }
    }

    #[tokio::test]
    async fn a_whole_attach_undoes_nothing_until_detached() {
        let mut steps = Logged {
            fail_at: None,
            log: Vec::new(),
        };
        attach(&mut steps).await.unwrap();
        assert!(steps.log.iter().all(|line| line.starts_with("run ")));
        assert_eq!(steps.log.len(), AttachStep::ALL.len());
        unwind(&mut steps, &AttachStep::ALL).await;
        assert_eq!(steps.log.last().unwrap(), "undo assign_sysid");
    }
}
