//! Whether each shutter really exposed a photo, and the sortie's exposure confirmation. A
//! `capture.recorded` only says the flight controller triggered: without a file or feedback the
//! observation counts are an upper bound.

use std::collections::{BTreeMap, BTreeSet};

use super::material::{PairingBasis, PhotoPairing, Shutter};
use super::vocabulary::{ExposureConfirmation, ExposureSource, UnjudgedReason};

#[derive(Debug, Clone, PartialEq)]
pub struct ExposureState {
    pub confirmation: ExposureConfirmation,
    /// Why it is not confirmed.
    pub reason: Option<UnjudgedReason>,
    /// Per shutter number. Empty for a group's combined state.
    pub sources: BTreeMap<u32, ExposureSource>,
    pub trigger_reports: u32,
    pub exposures_confirmed: Option<u32>,
    pub capture_files: Option<u32>,
    /// Files and triggers matched only by count and order: a double shot and a miss can cancel.
    pub order_only: bool,
    /// Shutters paired to files that have no photo: never exposed, so out of the observations.
    pub unexposed: BTreeSet<u32>,
}

pub fn confirm_exposures(
    shutters: &[Shutter],
    capture_files: Option<u32>,
    pairing: Option<&PhotoPairing>,
) -> ExposureState {
    let triggers = shutters.len() as u32;
    let numbers: Vec<u32> = shutters.iter().map(|s| s.number).collect();
    if let Some(pairing) = pairing.filter(|p| p.basis != PairingBasis::None && !p.paired.is_empty())
    {
        let linked: BTreeSet<u32> = pairing.paired.iter().map(|(number, _)| *number).collect();
        let sources = numbers
            .iter()
            .map(|&n| {
                let source = if linked.contains(&n) {
                    ExposureSource::File
                } else {
                    ExposureSource::TriggerOnly
                };
                (n, source)
            })
            .collect();
        let confirmed = Some(linked.len() as u32);
        if !pairing.unpaired_photos.is_empty() {
            // A photo no shutter took has no known place, so nothing near it is confirmed.
            return ExposureState {
                confirmation: ExposureConfirmation::UpperBound,
                reason: Some(UnjudgedReason::ShutterEventsMissing),
                sources,
                trigger_reports: triggers,
                exposures_confirmed: confirmed,
                capture_files,
                order_only: false,
                unexposed: BTreeSet::new(),
            };
        }
        return ExposureState {
            confirmation: ExposureConfirmation::Confirmed,
            reason: None,
            sources,
            trigger_reports: triggers,
            exposures_confirmed: confirmed,
            capture_files,
            order_only: false,
            unexposed: numbers
                .iter()
                .copied()
                .filter(|n| !linked.contains(n))
                .collect(),
        };
    }
    let all = |source| numbers.iter().map(|&n| (n, source)).collect();
    let upper = |reason, capture_files| ExposureState {
        confirmation: ExposureConfirmation::UpperBound,
        reason: Some(reason),
        sources: all(ExposureSource::TriggerOnly),
        trigger_reports: triggers,
        exposures_confirmed: None,
        capture_files,
        order_only: false,
        unexposed: BTreeSet::new(),
    };
    match capture_files {
        None => upper(UnjudgedReason::ExposureUnconfirmed, None),
        Some(files) if files == triggers => ExposureState {
            confirmation: ExposureConfirmation::Confirmed,
            reason: None,
            sources: all(ExposureSource::File),
            trigger_reports: triggers,
            exposures_confirmed: Some(triggers),
            capture_files: Some(files),
            order_only: true,
            unexposed: BTreeSet::new(),
        },
        Some(files) if files < triggers => {
            upper(UnjudgedReason::PhotoFilesMissingUnmapped, Some(files))
        }
        Some(files) => upper(UnjudgedReason::CaptureLinkMissing, Some(files)),
    }
}

/// The group's state: one unconfirmed sortie bounds the whole group.
pub fn combined(states: &[ExposureState]) -> ExposureState {
    if states.len() == 1 {
        return states[0].clone();
    }
    let worse = states
        .iter()
        .find(|s| s.confirmation != ExposureConfirmation::Confirmed)
        .unwrap_or(&states[0]);
    let sum = |field: fn(&ExposureState) -> Option<u32>| {
        states
            .iter()
            .map(field)
            .try_fold(0, |total, n| n.map(|n| total + n))
    };
    ExposureState {
        confirmation: worse.confirmation,
        reason: worse.reason,
        sources: BTreeMap::new(),
        trigger_reports: states.iter().map(|s| s.trigger_reports).sum(),
        exposures_confirmed: sum(|s| s.exposures_confirmed),
        capture_files: sum(|s| s.capture_files),
        order_only: states.iter().any(|s| s.order_only),
        unexposed: BTreeSet::new(),
    }
}
