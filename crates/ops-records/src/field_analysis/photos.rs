//! The photos of an auto run: the analyser's own retrieval of the `capture` files under the
//! landing rules, or a person's job when the sortie is theirs, and the capture records joined from
//! what the archive holds. Every wait ends: see the photo exit table of the design.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use record_api::capture::{CalibrationFile, CaptureSet};
use simi_store::StoreError;

use super::colmap::PosePrior;
use super::runner::Joined;
use super::{
    CAPTURE_ROLE, End, FieldAnalysis, FieldReason, FieldState, Inner, Member, PhotoLoss, WAIT_MS,
};
use crate::RecordsError;
use crate::archive_io::{ANCHOR_READ_MARGIN_MS, window_anchors};
use crate::capture_join::{self, JoinInput};
use crate::index::{self, IndexedSortie};
use crate::listing::{CompanionListing, OfferedSortie};
use crate::retrieval::{
    self, RetrievalJob, RetrievalReason, RetrievalState, Starter, Taken, chosen_files,
};

/// How often a stopped photo job is started again, and an unread listing read again.
const LIST_AGAIN: Duration = crate::cache::DEFER_RECHECK;

/// Where the wait for one sortie's photos stands.
enum Photos {
    /// Held: the capture files the archive has now.
    Held,
    /// The job named, or none yet, has not ended.
    Waiting,
    Gone(End),
}

fn unavailable(member: &Member, job_id: Option<i64>, reason: PhotoLoss) -> End {
    End::NotAnalysable(FieldReason::PhotosUnavailable {
        device_id: member.key.device.to_string(),
        sortie_id: member.key.sortie.to_string(),
        job_id,
        reason,
    })
}

fn held_captures(held: &IndexedSortie) -> usize {
    held.files
        .iter()
        .filter(|file| file.role == CAPTURE_ROLE)
        .count()
}

/// What an ended job means for the wait. `None` while it may still end otherwise.
fn ended(member: &Member, job: &RetrievalJob) -> Option<Photos> {
    let gone = |reason| Some(Photos::Gone(unavailable(member, Some(job.id), reason)));
    match job.state {
        RetrievalState::Verified => Some(Photos::Held),
        RetrievalState::Running | RetrievalState::PausedArmed | RetrievalState::Paused => None,
        RetrievalState::Cancelled if job.reason == Some(RetrievalReason::SortieDeleted) => {
            Some(Photos::Gone(End::Abandoned))
        }
        RetrievalState::Cancelled => gone(PhotoLoss::Cancelled),
        RetrievalState::Superseded => Some(Photos::Gone(End::Abandoned)),
        RetrievalState::Interrupted | RetrievalState::Failed
            if retrieval::retry_may_cure(job.state, job.reason) =>
        {
            None
        }
        RetrievalState::Interrupted | RetrievalState::Failed => gone(match job.reason {
            Some(reason) => PhotoLoss::Retrieval(reason),
            None => PhotoLoss::Retrieval(RetrievalReason::TaskFailed),
        }),
    }
}

impl Inner {
    /// Every sortie's photos, one sortie after another, and `deferred` before a job starts while
    /// the guard blocks background work.
    pub(super) async fn gather(
        &self,
        analysis: &mut FieldAnalysis,
        members: &[Member],
        landed_at_ms: i64,
    ) -> Result<(), End> {
        self.set_state(analysis, FieldState::RetrievingPhotos).await;
        for member in members {
            self.photos_of(analysis, member, landed_at_ms + WAIT_MS)
                .await?;
        }
        Ok(())
    }

    async fn photos_of(
        &self,
        analysis: &mut FieldAnalysis,
        member: &Member,
        deadline_ms: i64,
    ) -> Result<(), End> {
        let mut jobs = self.parts.retrievals.subscribe();
        let mut own: Option<i64> = None;
        let mut last_job: Option<i64> = None;
        let mut next_start_ms = i64::MIN;
        loop {
            let (held, found) = self.read_jobs(member, own).await?;
            let Some(held) = held.filter(|held| held.row.generation == member.generation) else {
                return Err(End::Abandoned);
            };
            if self.is_released(analysis.id) {
                return Err(End::Abandoned);
            }
            let now = self.wall_ms();
            if now >= deadline_ms {
                return Err(unavailable(member, last_job, PhotoLoss::WaitExpired));
            }
            let mut start = false;
            let state = if let Some(job) = &found.own {
                last_job = Some(job.id);
                match ended(member, job) {
                    Some(state) => state,
                    None if job.state.is_stopped() && !found.person_owned => {
                        start = true;
                        Photos::Waiting
                    }
                    None => Photos::Waiting,
                }
            } else if found.person_owned {
                match &found.person {
                    Some(job) => {
                        last_job = Some(job.id);
                        match ended(member, job) {
                            Some(Photos::Held) if held_captures(&held) == 0 => Photos::Gone(
                                unavailable(member, Some(job.id), PhotoLoss::NotChosen),
                            ),
                            Some(state) => state,
                            None => Photos::Waiting,
                        }
                    }
                    None if held_captures(&held) > 0 => Photos::Held,
                    None => Photos::Waiting,
                }
            } else {
                start = true;
                Photos::Waiting
            };
            match state {
                Photos::Held => return Ok(()),
                Photos::Gone(end) => return Err(end),
                Photos::Waiting => {}
            }
            if start && now >= next_start_ms {
                next_start_ms = now + i64::try_from(LIST_AGAIN.as_millis()).unwrap_or(i64::MAX);
                let blockers = self.auto_blockers();
                if !blockers.is_empty() {
                    self.defer(analysis, &blockers, deadline_ms - WAIT_MS)
                        .await?;
                    self.set_state(analysis, FieldState::RetrievingPhotos).await;
                    next_start_ms = i64::MIN;
                    continue;
                }
                let started = self.start_photos(member, &held).await?;
                if started.is_some() {
                    own = started;
                } else if own.is_none()
                    && held_captures(&held) > 0
                    && self.all_listed_held(member, &held).await
                {
                    return Ok(());
                }
                continue;
            }
            let left = Duration::from_millis(u64::try_from(deadline_ms - now).unwrap_or(0));
            let pause = if start {
                Duration::from_millis(u64::try_from(next_start_ms - now).unwrap_or(0))
            } else {
                LIST_AGAIN
            };
            tokio::select! {
                changed = jobs.changed() => {
                    if changed.is_err() {
                        return Err(End::Stopping);
                    }
                }
                () = tokio::time::sleep(pause.min(left)) => {}
            }
        }
    }

    async fn read_jobs(
        &self,
        member: &Member,
        own: Option<i64>,
    ) -> Result<(Option<IndexedSortie>, retrieval::PhotoJobs), End> {
        let key = member.key.clone();
        self.parts
            .store
            .read(move |conn| {
                Ok::<_, StoreError>((
                    index::get(conn, &key)?,
                    retrieval::photo_jobs(conn, &key, own)?,
                ))
            })
            .await
            .map_err(|error| {
                tracing::error!(%error, "field analysis photo jobs not read");
                End::Storage
            })
    }

    /// Whether the archive holds every capture file the vehicle lists of the generation, or the
    /// vehicle lists none of it any more.
    async fn all_listed_held(&self, member: &Member, held: &IndexedSortie) -> bool {
        match self.offer(member).await {
            Ok(Some(offer)) => {
                let have: HashSet<(&str, &str)> = held
                    .files
                    .iter()
                    .map(|file| (file.path.as_str(), file.sha256.as_str()))
                    .collect();
                offer
                    .files
                    .iter()
                    .filter(|file| file.role == CAPTURE_ROLE)
                    .all(|file| have.contains(&(file.path.as_str(), file.sha256.as_str())))
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// The vehicle's offer of the member's sortie, `None` when it lists it no longer, `Err` when
    /// the listing did not read.
    async fn offer(&self, member: &Member) -> Result<Option<OfferedSortie>, ()> {
        match self
            .parts
            .retrievals
            .parts()
            .listings
            .list(member.sysid)
            .await
        {
            CompanionListing::Paired {
                listing: Ok(listing),
                ..
            } => Ok(listing
                .sorties
                .into_iter()
                .find(|offer| offer.sortie == member.key.sortie)),
            _ => Err(()),
        }
    }

    /// Starts or resumes the analyser's photo job of the member's `capture` files. `Some(id)` once
    /// a job runs; `None` when there is nothing to fetch or it cannot start yet.
    async fn start_photos(
        &self,
        member: &Member,
        held: &IndexedSortie,
    ) -> Result<Option<i64>, End> {
        let offer = match self.offer(member).await {
            Ok(Some(offer)) => offer,
            Ok(None) => return Err(unavailable(member, None, PhotoLoss::NotOnVehicle)),
            Err(()) => return Ok(None),
        };
        if offer.generation > member.generation {
            return Err(End::Abandoned);
        }
        if offer.generation < member.generation {
            return Ok(None);
        }
        let paths: Vec<String> = offer
            .files
            .iter()
            .filter(|file| file.role == CAPTURE_ROLE)
            .map(|file| file.path.clone())
            .collect();
        if paths.is_empty() {
            return if held_captures(held) > 0 {
                Ok(None)
            } else {
                Err(End::NotAnalysable(FieldReason::NoPhotos))
            };
        }
        let have: HashSet<(&str, &str)> = held
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.sha256.as_str()))
            .collect();
        let chosen = chosen_files(&offer, Some(&paths)).map_err(|_| End::Abandoned)?;
        if chosen
            .iter()
            .all(|file| have.contains(&(file.path.as_str(), file.sha256.as_str())))
        {
            return Ok(None);
        }
        let device = member.key.device.clone();
        let starter = Starter::Field {
            stopping: Arc::clone(&self.stopping),
        };
        match self
            .parts
            .retrievals
            .start_offer(&starter, member.sysid, device, offer, chosen)
            .await
        {
            Ok(Taken::Job(job)) => Ok(Some(job.id)),
            Ok(Taken::PersonOwned) => Ok(None),
            Ok(Taken::NotResumable) => {
                let (_, found) = self.read_jobs(member, None).await?;
                let open = found.open.as_ref();
                Err(unavailable(
                    member,
                    open.map(|job| job.id),
                    PhotoLoss::Retrieval(
                        open.and_then(|job| job.reason)
                            .unwrap_or(RetrievalReason::TaskFailed),
                    ),
                ))
            }
            Ok(Taken::Stopped) => Err(End::Stopping),
            Err(RecordsError::StorageInsufficient { .. }) => {
                Err(unavailable(member, None, PhotoLoss::StorageInsufficient))
            }
            Err(RecordsError::GenerationRegressed { .. }) => Err(End::Abandoned),
            Err(error) => {
                tracing::info!(%error, sortie = %member.key.sortie, "field photo job not started yet");
                Ok(None)
            }
        }
    }

    /// The capture records of every sortie of the run, named `<device>/<sortie>/<generation>/<path>`.
    pub(super) async fn join(&self, members: &[Member]) -> Result<Joined, End> {
        let mut set = CaptureSet {
            records: Vec::new(),
            calibrations: Vec::new(),
        };
        let mut images = Vec::new();
        let mut priors = Vec::new();
        let mut held_any = false;
        for member in members {
            let key = member.key.clone();
            let sysid = member.sysid;
            let (held, anchors) =
                self.parts
                    .store
                    .read(move |conn| {
                        let held = index::get(conn, &key)?;
                        let anchors = match held.as_ref().and_then(|held| {
                            Some((held.row.armed_at_ms?, held.row.disarmed_at_ms?))
                        }) {
                            Some((armed, disarmed)) => window_anchors(
                                conn,
                                sysid,
                                armed.saturating_sub(ANCHOR_READ_MARGIN_MS),
                                disarmed.saturating_add(ANCHOR_READ_MARGIN_MS),
                            )?,
                            None => Vec::new(),
                        };
                        Ok::<_, StoreError>((held, anchors))
                    })
                    .await
                    .map_err(|_| End::Storage)?;
            let Some(held) = held.filter(|held| held.row.generation == member.generation) else {
                return Err(End::Abandoned);
            };
            held_any |= held_captures(&held) > 0;
            let cameras = self.parts.context.cameras(sysid).await.unwrap_or_default();
            let input = JoinInput {
                dir: self
                    .parts
                    .retrievals
                    .parts()
                    .archive
                    .generation_dir(&member.key, member.generation),
                sortie: held,
                cameras,
                anchors,
                flown_upload_id: Some(member.plan.upload_id),
            };
            let joined = tokio::task::spawn_blocking(move || capture_join::join(&input))
                .await
                .map_err(|_| End::Storage)?;
            let mut part = match joined {
                Ok(part) => part,
                Err(error) => {
                    tracing::warn!(?error, sortie = %member.key.sortie, "capture records unavailable");
                    return Err(End::NotAnalysable(FieldReason::CaptureRecordsUnavailable));
                }
            };
            let prefix = format!(
                "{}/{}/{}",
                member.key.device, member.key.sortie, member.generation
            );
            part.records.sort_by_key(|record| record.seq);
            for record in &mut part.records {
                record.image.name = format!("{prefix}/{}", record.image.name);
                images.push(record.image.name.clone());
                if let Some(position) = &record.position {
                    priors.push(PosePrior {
                        image: record.image.name.clone(),
                        lat_lon_h: [position.lat_deg, position.lon_deg, position.h_ellipsoid_m],
                        sigma_m: (f64::from(position.sigma_h_m), f64::from(position.sigma_v_m)),
                    });
                }
            }
            set.records.extend(part.records);
            for calibration in part.calibrations {
                if !set
                    .calibrations
                    .iter()
                    .any(|known: &CalibrationFile| known.name == calibration.name)
                {
                    set.calibrations.push(calibration);
                }
            }
        }
        if set.records.is_empty() {
            return Err(End::NotAnalysable(if held_any {
                FieldReason::CaptureRecordsUnavailable
            } else {
                FieldReason::NoPhotos
            }));
        }
        Ok(Joined {
            set,
            images,
            priors,
        })
    }
}
