use super::*;
use crate::approval::{Approval, ApprovalRecord, Archival, Revocation};
use crate::{ModelApprovalBasis, ModelCountedEvidence};

const REVOKED_AT_MS: i64 = 1_765_000_002_000;

const EVIDENCE: [Option<EvidenceVerdict>; 4] = [
    None,
    Some(EvidenceVerdict::None),
    Some(EvidenceVerdict::Failing),
    Some(EvidenceVerdict::Passing),
];

fn record() -> ApprovalRecord {
    ApprovalRecord {
        by: "user:admin".to_owned(),
        at_ms: 1_765_000_001_000,
        basis: ModelApprovalBasis::Standard,
        reason: "bench passed".to_owned(),
        evidence_digest: "d".repeat(64),
        counted: ModelCountedEvidence {
            studio: 1,
            person: 0,
        },
    }
}

fn archival() -> Archival {
    Archival {
        by: "user:admin".to_owned(),
        at_ms: 1_765_000_003_000,
    }
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Pending,
    Approved,
    Revoked,
}

fn approval(kind: Kind) -> Approval {
    match kind {
        Kind::Pending => Approval::Pending,
        Kind::Approved => Approval::Approved(record()),
        Kind::Revoked => Approval::Revoked {
            approved: record(),
            revocation: Revocation {
                by: "user:admin".to_owned(),
                at_ms: REVOKED_AT_MS,
                reason: "false positives".to_owned(),
            },
        },
    }
}

type Answer = Result<ApprovalState, GateError>;

/// Table D of the design, one entry per live (approval, archived, evidence) with the real and
/// sim answers.
fn live_expectation(
    kind: Kind,
    archived: bool,
    evidence: Option<EvidenceVerdict>,
) -> (Answer, Answer) {
    let revoked = Err(GateError::ModelRevoked {
        revoked_at_ms: REVOKED_AT_MS,
    });
    match (kind, archived) {
        (Kind::Revoked, _) => (revoked, revoked),
        (Kind::Pending | Kind::Approved, true) => {
            (Err(GateError::ModelArchived), Err(GateError::ModelArchived))
        }
        (Kind::Pending, false) => (
            Err(GateError::ApprovalRequired),
            if evidence == Some(EvidenceVerdict::Passing) {
                Ok(ApprovalState::Validated)
            } else {
                Ok(ApprovalState::Imported)
            },
        ),
        (Kind::Approved, false) => (Ok(ApprovalState::Approved), Ok(ApprovalState::Approved)),
    }
}

#[test]
fn deploy_gate_matrix() {
    let mut cases: Vec<(String, Presence, Answer, Answer)> = vec![
        (
            "absent".to_owned(),
            Presence::Absent,
            Err(GateError::UnknownModel),
            Err(GateError::UnknownModel),
        ),
        (
            "tombstoned".to_owned(),
            Presence::Tombstoned {
                revoked_at_ms: 1_765_000_009_000,
            },
            Err(GateError::ModelRevoked {
                revoked_at_ms: 1_765_000_009_000,
            }),
            Err(GateError::ModelRevoked {
                revoked_at_ms: 1_765_000_009_000,
            }),
        ),
    ];
    for kind in [Kind::Pending, Kind::Approved, Kind::Revoked] {
        for archived in [false, true] {
            for evidence in EVIDENCE {
                let (real, sim) = live_expectation(kind, archived, evidence);
                cases.push((
                    format!("live {kind:?}, archived {archived}, evidence {evidence:?}"),
                    Presence::Live {
                        lifecycle: Lifecycle {
                            approval: approval(kind),
                            archived: archived.then(archival),
                        },
                        evidence,
                    },
                    real,
                    sim,
                ));
            }
        }
    }
    for (case, presence, real, sim) in cases {
        assert_eq!(
            deploy_gate(&presence, Target::Real),
            real,
            "{case}, real target"
        );
        assert_eq!(
            deploy_gate(&presence, Target::Sim),
            sim,
            "{case}, sim target"
        );
    }
}
