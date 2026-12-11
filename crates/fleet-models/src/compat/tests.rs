use std::time::Duration;

use serde_json::{Value, json};
use simi_wire::ai::CapabilityReport;

use super::*;
use crate::{ModelApproval, ModelFormat, ModelLifecycle};

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MIB: u64 = 1024 * 1024;
const AT_MS: i64 = 1_765_000_000_000;

fn model(format: ModelFormat, drone_runtime_supported: bool, size: u64) -> Model {
    Model {
        sha256: SHA.to_owned(),
        format,
        drone_runtime_supported,
        size,
        filename: "det.onnx".to_owned(),
        name: None,
        version: None,
        labels: Vec::new(),
        notes: None,
        metadata: None,
        uploaded_by: "user:admin".to_owned(),
        uploaded_at: AT_MS,
        lifecycle: ModelLifecycle {
            approval: ModelApproval::Pending,
            archived: None,
        },
    }
}

/// An 8 MiB ONNX model the drone runs.
fn onnx() -> Model {
    model(ModelFormat::Onnx, true, 8 * MIB)
}

/// A `.pt` model the drone cannot run.
fn pytorch() -> Model {
    model(ModelFormat::Pytorch, false, 8 * MIB)
}

fn report(body: Value) -> CapabilityReport {
    serde_json::from_value(body).unwrap()
}

fn seen_at(ai: Value, age: Duration) -> Observed {
    let mut body = json!({});
    body["ai"] = ai;
    Observed::Seen {
        report: report(body),
        at_ms: AT_MS,
        age,
    }
}

fn fresh(ai: Value) -> Observed {
    seen_at(ai, Duration::from_secs(5))
}

fn slot(sha256: &str, backend: Option<&str>) -> Value {
    match backend {
        Some(backend) => {
            json!({ "release_digest": "r1", "blob_sha256": sha256, "backend": backend })
        }
        None => json!({ "release_digest": "r1", "blob_sha256": sha256 }),
    }
}

fn unknown(reason: CompatibilityUnknownReason) -> CompatibilityVerdict {
    CompatibilityVerdict::Unknown { reason }
}

fn available(backend: &str) -> CompatibilityVerdict {
    CompatibilityVerdict::Available {
        backend: backend.to_owned(),
    }
}

fn build_required(alternative: Option<&str>) -> CompatibilityVerdict {
    CompatibilityVerdict::BuildRequired {
        backend: "tensorrt".to_owned(),
        alternative: alternative.map(str::to_owned),
    }
}

struct Rule {
    case: &'static str,
    model: Model,
    observed: Observed,
    verdict: CompatibilityVerdict,
}

fn rules() -> Vec<Rule> {
    use CompatibilityUnknownReason as U;
    vec![
        Rule {
            case: "1 no companion",
            model: onnx(),
            observed: Observed::NoCompanion,
            verdict: unknown(U::NoCompanion),
        },
        Rule {
            case: "2 never observed",
            model: onnx(),
            observed: Observed::Never,
            verdict: unknown(U::NeverObserved),
        },
        Rule {
            case: "3 agent too old",
            model: onnx(),
            observed: Observed::AgentTooOld {
                at_ms: AT_MS,
                age: Duration::from_secs(5),
            },
            verdict: unknown(U::AgentTooOld),
        },
        Rule {
            case: "4 unreadable",
            model: onnx(),
            observed: Observed::Unreadable {
                at_ms: AT_MS,
                age: Duration::from_secs(5),
            },
            verdict: unknown(U::FactsUnreadable),
        },
        Rule {
            case: "5 no ai block",
            model: onnx(),
            observed: Observed::Seen {
                report: report(json!({ "capabilities": ["ai_deploy"] })),
                at_ms: AT_MS,
                age: Duration::from_secs(5),
            },
            verdict: unknown(U::CapabilityUnknown),
        },
        Rule {
            case: "6 ai schema 2, even with the model active",
            model: onnx(),
            observed: fresh(json!({
                "schema_version": 2,
                "backends": ["onnxruntime"],
                "workloads": { "default": { "slots": { "active": slot(SHA, None) } } }
            })),
            verdict: unknown(U::AiSchemaUnsupported),
        },
        Rule {
            case: "7 active slot, before format and backend rules",
            model: pytorch(),
            observed: fresh(json!({
                "schema_version": 1,
                "backends": [],
                "workloads": { "detect": { "slots": { "active": slot(SHA, Some("onnxruntime")) } } }
            })),
            verdict: CompatibilityVerdict::Active {
                backend: Some("onnxruntime".to_owned()),
            },
        },
        Rule {
            case: "7 previous slot",
            model: onnx(),
            observed: fresh(json!({
                "backends": ["onnxruntime"],
                "workloads": { "default": { "slots": {
                    "active": slot(OTHER, Some("onnxruntime")),
                    "previous": slot(SHA, None)
                } } }
            })),
            verdict: CompatibilityVerdict::Installed {
                slot: CompatibilitySlot::Previous,
                backend: None,
            },
        },
        Rule {
            case: "7 staging slot",
            model: onnx(),
            observed: fresh(json!({
                "backends": ["onnxruntime"],
                "workloads": { "default": { "slots": { "staging": slot(SHA, Some("tensorrt")) } } }
            })),
            verdict: CompatibilityVerdict::Installed {
                slot: CompatibilitySlot::Staging,
                backend: Some("tensorrt".to_owned()),
            },
        },
        Rule {
            case: "7 a slot without blob_sha256 matches nothing",
            model: onnx(),
            observed: fresh(json!({
                "backends": ["onnxruntime"],
                "workloads": { "default": { "slots": { "active": { "release_digest": "r1" } } } }
            })),
            verdict: available("onnxruntime"),
        },
        Rule {
            case: "8 format unsupported, before unknown backends",
            model: pytorch(),
            observed: fresh(json!({ "schema_version": 1 })),
            verdict: CompatibilityVerdict::Unavailable {
                reason: CompatibilityUnavailableReason::FormatUnsupported,
            },
        },
        Rule {
            case: "9 backends unknown, before storage",
            model: onnx(),
            observed: fresh(json!({ "schema_version": 1, "storage": { "free_mb": 0 } })),
            verdict: unknown(U::BackendsUnknown),
        },
        Rule {
            case: "10 no backend",
            model: onnx(),
            observed: fresh(json!({ "backends": [], "storage": { "free_mb": 0 } })),
            verdict: CompatibilityVerdict::SetupRequired {
                reason: CompatibilitySetupReason::NoAiBackend,
            },
        },
        Rule {
            case: "11 neither tensorrt nor onnxruntime, before storage",
            model: onnx(),
            observed: fresh(
                json!({ "backends": ["rknn", "openvino"], "storage": { "free_mb": 0 } }),
            ),
            verdict: CompatibilityVerdict::Unavailable {
                reason: CompatibilityUnavailableReason::BackendUnsupported,
            },
        },
        Rule {
            case: "12 free storage under the model size",
            model: onnx(),
            observed: fresh(json!({ "backends": ["onnxruntime"], "storage": { "free_mb": 7 } })),
            verdict: CompatibilityVerdict::SetupRequired {
                reason: CompatibilitySetupReason::InsufficientStorage,
            },
        },
        Rule {
            case: "12 before an engine build",
            model: onnx(),
            observed: fresh(json!({ "backends": ["tensorrt"], "storage": { "free_mb": 7 } })),
            verdict: CompatibilityVerdict::SetupRequired {
                reason: CompatibilitySetupReason::InsufficientStorage,
            },
        },
        Rule {
            case: "12 free storage equal to the model size is enough",
            model: onnx(),
            observed: fresh(json!({ "backends": ["onnxruntime"], "storage": { "free_mb": 8 } })),
            verdict: available("onnxruntime"),
        },
        Rule {
            case: "12 unknown free storage does not refuse",
            model: onnx(),
            observed: fresh(json!({ "backends": ["onnxruntime"] })),
            verdict: available("onnxruntime"),
        },
        Rule {
            case: "13 tensorrt without an engine, onnxruntime as the alternative",
            model: onnx(),
            observed: fresh(json!({ "backends": ["tensorrt", "onnxruntime"] })),
            verdict: build_required(Some("onnxruntime")),
        },
        Rule {
            case: "13 tensorrt is preferred whatever order the agent lists",
            model: onnx(),
            observed: fresh(json!({ "backends": ["onnxruntime", "tensorrt"] })),
            verdict: build_required(Some("onnxruntime")),
        },
        Rule {
            case: "13 tensorrt alone without an engine",
            model: onnx(),
            observed: fresh(json!({
                "backends": [{ "name": "tensorrt", "version": "10.3" }],
                "engine_cache": [{ "blob_sha256": OTHER }]
            })),
            verdict: build_required(None),
        },
        Rule {
            case: "14 tensorrt with an engine for this model",
            model: onnx(),
            observed: fresh(json!({
                "backends": ["tensorrt", "onnxruntime"],
                "engine_cache": [{ "blob_sha256": SHA, "precision": "fp16" }]
            })),
            verdict: available("tensorrt"),
        },
        Rule {
            case: "14 onnxruntime alone",
            model: onnx(),
            observed: fresh(json!({ "backends": ["onnxruntime"], "storage": { "free_mb": 100 } })),
            verdict: available("onnxruntime"),
        },
    ]
}

#[test]
fn compatibility_rules() {
    for rule in rules() {
        assert_eq!(
            judge(&rule.model, &rule.observed).verdict,
            rule.verdict,
            "table F row {}",
            rule.case
        );
    }

    let onnxruntime = json!({ "backends": ["onnxruntime"] });
    let tensorrt = json!({ "backends": ["tensorrt"] });
    let active = json!({
        "backends": ["onnxruntime"],
        "workloads": { "default": { "slots": { "active": slot(SHA, None) } } }
    });
    let freshness = [
        (
            "available at 60 s",
            seen_at(onnxruntime.clone(), Duration::from_secs(60)),
            false,
            true,
        ),
        (
            "available just past 60 s",
            seen_at(onnxruntime.clone(), Duration::from_millis(60_001)),
            true,
            false,
        ),
        (
            "available at 61 s",
            seen_at(onnxruntime, Duration::from_secs(61)),
            true,
            false,
        ),
        (
            "build_required at 60 s",
            seen_at(tensorrt.clone(), Duration::from_secs(60)),
            false,
            true,
        ),
        (
            "build_required at 61 s",
            seen_at(tensorrt, Duration::from_secs(61)),
            true,
            false,
        ),
        (
            "active is not deployable",
            seen_at(active, Duration::from_secs(5)),
            false,
            false,
        ),
        (
            "setup_required is not deployable",
            fresh(json!({ "backends": [] })),
            false,
            false,
        ),
        (
            "unavailable is not deployable",
            fresh(json!({ "backends": ["rknn"] })),
            false,
            false,
        ),
        ("never observed", Observed::Never, false, false),
        ("no companion", Observed::NoCompanion, false, false),
        (
            "agent too old at 61 s",
            Observed::AgentTooOld {
                at_ms: AT_MS,
                age: Duration::from_secs(61),
            },
            true,
            false,
        ),
    ];
    for (case, observed, stale, deployable_now) in freshness {
        let judged = judge(&onnx(), &observed);
        assert_eq!(judged.stale, stale, "stale: {case}");
        assert_eq!(
            judged.deployable_now, deployable_now,
            "deployable_now: {case}"
        );
    }
}

/// A verdict of the old `judge_compatibility`
/// (`dx-sky_gcs/backend/model_registry/model_compatibility.py`).
struct OldVerdict {
    state: &'static str,
    reason: &'static str,
    backend: Option<&'static str>,
    slot: Option<&'static str>,
    alternative: Option<&'static str>,
}

/// An old case whose inputs still exist, as today's agent reports it. Each `old` is what
/// `judge_compatibility` answers for an approved, live release whose workload, runtime contract
/// and output adapter the vehicle lists, supporting both backends, with no memory or storage
/// minimum, so only the inputs below decide.
struct OldCase {
    case: &'static str,
    report: Value,
    old: OldVerdict,
}

/// Old reasons this subset leaves out, and why.
const EXCLUDED: &[(&str, &str)] = &[
    ("release_archived", "approval lives in the gate (F13)"),
    ("release_revoked", "approval lives in the gate (F13)"),
    ("approval_required", "approval lives in the gate (F13)"),
    (
        "workload_unsupported",
        "the release manifest's workload was dropped (G5-21)",
    ),
    (
        "runtime_contract_unsupported",
        "the release manifest's contract was dropped (G5-21)",
    ),
    (
        "output_adapter_unsupported",
        "the release manifest's adapter was dropped (G5-21)",
    ),
    (
        "insufficient_memory",
        "the release manifest's memory minimum was dropped (G5-21)",
    ),
    (
        "insufficient_storage",
        "the old threshold was the manifest's min_storage_mb, dropped (G5-21)",
    ),
];

fn old_cases() -> Vec<OldCase> {
    vec![
        OldCase {
            case: "no ai block",
            report: json!({ "capabilities": ["ai_deploy"] }),
            old: OldVerdict {
                state: "UNKNOWN",
                reason: "capability_unknown",
                backend: None,
                slot: None,
                alternative: None,
            },
        },
        OldCase {
            case: "installed in the active slot",
            report: json!({ "ai": {
                "backends": ["tensorrt", "onnxruntime"],
                "workloads": { "default": { "slots": { "active": slot(SHA, Some("tensorrt")) } } }
            } }),
            old: OldVerdict {
                state: "ACTIVE",
                reason: "active",
                backend: Some("tensorrt"),
                slot: Some("active"),
                alternative: None,
            },
        },
        OldCase {
            case: "installed in the previous slot",
            report: json!({ "ai": {
                "backends": ["onnxruntime"],
                "workloads": { "default": { "slots": { "previous": slot(SHA, Some("onnxruntime")) } } }
            } }),
            old: OldVerdict {
                state: "INSTALLED",
                reason: "previous",
                backend: Some("onnxruntime"),
                slot: Some("previous"),
                alternative: None,
            },
        },
        OldCase {
            case: "installed in the staging slot",
            report: json!({ "ai": {
                "backends": ["onnxruntime"],
                "workloads": { "default": { "slots": { "staging": slot(SHA, None) } } }
            } }),
            old: OldVerdict {
                state: "INSTALLED",
                reason: "staging",
                backend: None,
                slot: Some("staging"),
                alternative: None,
            },
        },
        OldCase {
            case: "no backend",
            report: json!({ "ai": { "backends": [] } }),
            old: OldVerdict {
                state: "SETUP_REQUIRED",
                reason: "no_ai_backend",
                backend: None,
                slot: None,
                alternative: None,
            },
        },
        OldCase {
            case: "backend unsupported",
            report: json!({ "ai": { "backends": ["rknn"] } }),
            old: OldVerdict {
                state: "UNAVAILABLE",
                reason: "backend_unsupported",
                backend: None,
                slot: None,
                alternative: None,
            },
        },
        OldCase {
            case: "tensorrt engine build with onnxruntime as the alternative",
            report: json!({ "ai": { "backends": ["tensorrt", "onnxruntime"] } }),
            old: OldVerdict {
                state: "BUILD_REQUIRED",
                reason: "engine_build_required",
                backend: Some("tensorrt"),
                slot: None,
                alternative: Some("onnxruntime"),
            },
        },
        OldCase {
            case: "tensorrt engine build without an alternative",
            report: json!({ "ai": { "backends": ["tensorrt"] } }),
            old: OldVerdict {
                state: "BUILD_REQUIRED",
                reason: "engine_build_required",
                backend: Some("tensorrt"),
                slot: None,
                alternative: None,
            },
        },
        OldCase {
            case: "onnxruntime only",
            report: json!({ "ai": { "backends": ["onnxruntime"] } }),
            old: OldVerdict {
                state: "AVAILABLE",
                reason: "ready",
                backend: Some("onnxruntime"),
                slot: None,
                alternative: None,
            },
        },
    ]
}

/// The old verdict in today's words. The old reason of an installed slot is the slot name.
fn todays_words(old: &OldVerdict) -> CompatibilityVerdict {
    let owned = |text: Option<&str>| text.map(str::to_owned);
    match (old.state, old.reason) {
        ("UNKNOWN", "capability_unknown") => unknown(CompatibilityUnknownReason::CapabilityUnknown),
        ("ACTIVE", _) => CompatibilityVerdict::Active {
            backend: owned(old.backend),
        },
        ("INSTALLED", _) => CompatibilityVerdict::Installed {
            slot: match old.slot {
                Some("previous") => CompatibilitySlot::Previous,
                Some("staging") => CompatibilitySlot::Staging,
                other => panic!("old installed slot {other:?}"),
            },
            backend: owned(old.backend),
        },
        ("SETUP_REQUIRED", "no_ai_backend") => CompatibilityVerdict::SetupRequired {
            reason: CompatibilitySetupReason::NoAiBackend,
        },
        ("UNAVAILABLE", "backend_unsupported") => CompatibilityVerdict::Unavailable {
            reason: CompatibilityUnavailableReason::BackendUnsupported,
        },
        ("BUILD_REQUIRED", "engine_build_required") => CompatibilityVerdict::BuildRequired {
            backend: old
                .backend
                .expect("old build_required names its backend")
                .to_owned(),
            alternative: owned(old.alternative),
        },
        ("AVAILABLE", "ready") => CompatibilityVerdict::Available {
            backend: old
                .backend
                .expect("old available names its backend")
                .to_owned(),
        },
        (state, reason) => panic!("old verdict {state} {reason} has no case here"),
    }
}

#[test]
fn compat_matches_python_subset() {
    for case in old_cases() {
        assert!(
            EXCLUDED
                .iter()
                .all(|(reason, _)| *reason != case.old.reason),
            "{} uses an excluded old reason",
            case.case
        );
        let observed = Observed::Seen {
            report: report(case.report),
            at_ms: AT_MS,
            age: Duration::from_secs(5),
        };
        assert_eq!(
            judge(&onnx(), &observed).verdict,
            todays_words(&case.old),
            "old case: {}",
            case.case
        );
    }
}
