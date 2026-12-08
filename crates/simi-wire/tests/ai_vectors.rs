use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_wire::ai::{
    ACTOR_ID_MAX, ACTOR_NAME_MAX, AI_LOGS_DEFAULT_LINES, AI_LOGS_MAX_LINES,
    ARMED_APPLY_EXCEPTION_PREFIX, ActivationPolicy, AgentReason, AgentState, AiBackend, AiBlock,
    AiCapability, AiControlRequest, AiControlResponse, AiDeployBlock, AiLogsQuery, AiLogsResponse,
    AiSection, AiStorage, ApprovalState, CapabilityReport, CommitState, Compute, ControlRefusal,
    ControlRequestError, DeployJobStatus, DeployKind, DeployPolicy, DeployRefusal, DeployRequest,
    DeploySchema, DeploySource, DisabledBySource, DownloadPolicy, EngineCacheEntry,
    FRAME_COORDINATE, GcsJobKind, GcsOnlyState, GcsReason, JobKind, LOG_TAIL_MAX_BYTES,
    LOG_TAIL_MAX_LINES, LoadingPhase, LogsRefusal, MAX_HZ, MAX_REGIONS, NMS_IOU, ProbationReport,
    ProbationVerdict, REASON_MAX, REGION_POINTS, REVISION_MIN, RegionMode, RequestId, RollbackKind,
    RollbackPolicy, RollbackRequest, RollbackWhen, RuntimeEngine, RuntimeState, SCORE_THRESHOLD,
    SelfTest, Slot, Slots, Stage, TASK_PROFILE_PATH, TOP_K, TaskProfile, TaskProfileBody,
    TaskProfileError, TestItemKey, TestItemState, Ticket, TransferRefusal, Video, VideoRelay,
    WaitingReason, Word, Workload, WorkloadRuntime,
};
use simi_wire::{ContentHash, canonical_json};

const RELEASE_DIGEST: &str = "9c5c619a2048d56adc8c504ffd741d44963a29d9fd8ccdcff677945e0385285a";
const BLOB_SHA256: &str = "c1f1a2fcbfcd352f0990b3a9b4d9815b9c234fe322232d0093bb90dcd9debf35";
const ROLLOUT_ID: &str = "0192f5a4-7c1e-7b3a-9d10-4e5f6a7b8c9d";
const PROFILE_ID: &str = "0192f5a4-1111-7abc-8def-0123456789ab";

fn vectors() -> Value {
    serde_json::from_str(include_str!("../vectors/vectors-ai.json")).expect("vectors-ai.json")
}

fn at<'a>(value: &'a Value, pointer: &str) -> &'a Value {
    value
        .pointer(pointer)
        .unwrap_or_else(|| panic!("{pointer} is missing"))
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    at(value, pointer)
        .as_str()
        .unwrap_or_else(|| panic!("{pointer} is not a string"))
}

fn u64_at(value: &Value, pointer: &str) -> u64 {
    at(value, pointer)
        .as_u64()
        .unwrap_or_else(|| panic!("{pointer} is not an unsigned integer"))
}

fn array<'a>(value: &'a Value, pointer: &str) -> &'a Vec<Value> {
    at(value, pointer)
        .as_array()
        .unwrap_or_else(|| panic!("{pointer} is not an array"))
}

fn object<'a>(value: &'a Value, pointer: &str) -> &'a serde_json::Map<String, Value> {
    at(value, pointer)
        .as_object()
        .unwrap_or_else(|| panic!("{pointer} is not an object"))
}

fn words<'a>(value: &'a Value, pointer: &str) -> Vec<&'a str> {
    array(value, pointer)
        .iter()
        .map(|word| {
            word.as_str()
                .unwrap_or_else(|| panic!("{pointer} holds a non-string"))
        })
        .collect()
}

fn word_set<'a>(value: &'a Value, pointers: &[&str]) -> BTreeSet<&'a str> {
    let mut set = BTreeSet::new();
    for pointer in pointers {
        for word in words(value, pointer) {
            assert!(set.insert(word), "{word} appears twice across {pointers:?}");
        }
    }
    set
}

fn names<T: Copy>(all: &[T], name: fn(T) -> &'static str) -> BTreeSet<&'static str> {
    all.iter().map(|&word| name(word)).collect()
}

fn ordered<T: Copy>(all: &[T], name: fn(T) -> &'static str) -> Vec<&'static str> {
    all.iter().map(|&word| name(word)).collect()
}

fn word<T: Copy>(word: &Word<T>, name: fn(T) -> &'static str) -> &str {
    match word {
        Word::Known(known) => name(*known),
        Word::Unknown(text) => text,
    }
}

fn parse<T: serde::de::DeserializeOwned>(value: &Value) -> T {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("{error}: {value}"))
}

fn to_json<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("serializes")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The agent's pydantic models declare some fields `float` and write them as JSON integers (`0`), which
/// read back as `0.0`. Numbers compare by value; everything else exactly.
fn same_json(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_json(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, x)| b.get(key).is_some_and(|y| same_json(x, y)))
        }
        _ => left == right,
    }
}

fn assert_same_json(left: &Value, right: &Value, what: &str) {
    assert!(
        same_json(left, right),
        "{what}\n  ours: {left}\nvector: {right}"
    );
}

#[test]
fn ai_vectors_canonical_json_rule() {
    let all = vectors();
    let rule = str_at(&all, "/canonical_json_rule");
    assert_eq!(
        rule,
        "json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False, allow_nan=False) -> UTF-8 -> sha256 lowercase hex"
    );
    let rendered = &all["task_profile"];
    let profile: TaskProfile = parse(at(rendered, "/rendered_file"));
    let text = str_at(rendered, "/rendered_file_canonical_json");
    assert_eq!(
        ContentHash::of(&profile).expect("hashes").to_string(),
        sha256_hex(text.as_bytes()),
        "ContentHash is sha256 of the canonical bytes, in lowercase hex"
    );
}

#[test]
fn ai_vectors_blob() {
    let all = vectors();
    let blob = &all["blob"];
    assert_eq!(
        sha256_hex(str_at(blob, "/bytes_utf8").as_bytes()),
        str_at(blob, "/sha256")
    );
    assert_eq!(str_at(blob, "/sha256"), BLOB_SHA256);
}

#[test]
fn ai_vectors_test_assets() {
    let all = vectors();
    let assets = object(&all, "/test_assets");
    assert_eq!(assets.len(), 2);
    for (path, asset) in assets {
        assert_eq!(
            sha256_hex(str_at(asset, "/bytes_utf8").as_bytes()),
            str_at(asset, "/sha256"),
            "{path}"
        );
    }
}

#[test]
fn ai_vectors_capabilities() {
    let all = vectors();
    let blocks = object(&all, "/capabilities");
    assert_eq!(blocks.len(), 3);
    let report: CapabilityReport = parse(&all["capabilities"]);

    let compute = report.compute.as_ref().expect("compute");
    assert_eq!(compute.memory_mb, Some(15872));
    assert_eq!(compute.gpu, None);
    assert_eq!(
        compute.os.as_deref(),
        Some("Debian GNU/Linux 12 (bookworm)")
    );
    let ai = report.ai.as_ref().expect("ai");
    assert!(ai.understood());
    assert_eq!(ai.simulated, Some(true));
    let backends = ai.backends.as_ref().expect("backends");
    assert_eq!(backends.len(), 1);
    assert_eq!(backends[0].name, "onnxruntime");
    assert_eq!(backends[0].providers, ["CPUExecutionProvider"]);
    let workload = &ai.workloads["camera.detection"];
    assert_eq!(workload.commit_state, Some(CommitState::Committed));
    let active = workload.slots.active.as_ref().expect("active slot");
    assert_eq!(
        active.release_digest,
        str_at(&all, "/release/release_digest")
    );
    assert_eq!(
        active.blob_sha256.as_deref(),
        Some(str_at(&all, "/blob/sha256"))
    );
    assert_eq!(
        active.test.as_ref().and_then(|test| test.passed),
        Some(true)
    );
    assert_eq!(workload.slots.previous, None);
    let runtime = workload.runtime.as_ref().expect("runtime");
    assert_eq!(runtime.stream_epoch, Some(3));
    assert_eq!(runtime.state, Some(RuntimeState::Running));
    assert_eq!(runtime.alive(), Some(true));
    assert_eq!(
        report.video,
        Video::Relay(Some(VideoRelay {
            port: Some(8554),
            path: Some("vehicle-200".to_owned()),
            stream_epoch: Some(3),
        }))
    );
    assert_no_redesign_fields(&report);

    let only_compute: CapabilityReport =
        parse(&json!({ "compute": all["capabilities"]["compute"] }));
    assert!(only_compute.compute.is_some());
    assert_eq!(
        only_compute.ai, None,
        "a missing ai block is unknown, not empty"
    );
    assert_eq!(only_compute.video, Video::Push);
    assert_eq!(only_compute.words, None);
    assert_eq!(only_compute.supports(AiCapability::AiDeploy), None);

    let words: CapabilityReport =
        parse(&json!({ "capabilities": ["ai_deploy", "ai_control", 7, "ai_logs"] }));
    assert_eq!(
        words.words.as_deref(),
        Some(
            &[
                "ai_deploy".to_owned(),
                "ai_control".to_owned(),
                "ai_logs".to_owned()
            ][..]
        )
    );
    assert_eq!(words.supports(AiCapability::AiControl), Some(true));
    assert_eq!(
        words.supports(AiCapability::AiRollbackDeferred),
        Some(false)
    );
}

fn assert_no_redesign_fields(report: &CapabilityReport) {
    let compute = report.compute.as_ref().expect("compute");
    assert_eq!((compute.memory_used_mb, compute.gpu_temp_c), (None, None));
    let ai = report.ai.as_ref().expect("ai");
    assert!(ai.engine_cache.is_empty());
    assert_eq!(
        ai.storage.as_ref().and_then(|storage| storage.total_mb),
        None
    );
    for workload in ai.workloads.values() {
        let Some(runtime) = &workload.runtime else {
            continue;
        };
        assert_eq!((runtime.enabled, &runtime.disabled_by), (None, &None));
        assert_eq!(runtime.dropped_ratio_10m, None);
        assert_eq!(runtime.process_starts_24h, None);
        assert_eq!((&runtime.engine, &runtime.profile_id), (&None, &None));
    }
}

fn transitions(all: &Value, kind: JobKind) -> BTreeSet<(String, String)> {
    let mut edges: Vec<&Value> = array(all, &format!("/deploy_vocabulary/transitions/{kind}"))
        .iter()
        .collect();
    if kind == JobKind::ModelRollback {
        edges.extend(array(
            all,
            "/ai_page_redesign/deploy/rollback_transitions_added",
        ));
    }
    edges
        .into_iter()
        .map(|edge| (str_at(edge, "/0").to_owned(), str_at(edge, "/1").to_owned()))
        .collect()
}

#[test]
fn ai_vectors_deploy_vocabulary() {
    let all = vectors();
    let vocabulary = &all["deploy_vocabulary"];
    assert_eq!(object(&all, "/deploy_vocabulary").len(), 15);

    assert_eq!(
        ordered(JobKind::ALL, JobKind::as_str),
        words(vocabulary, "/job_kinds")
    );
    assert_eq!(
        [
            DeployKind::ModelDeploy.as_str(),
            RollbackKind::ModelRollback.as_str()
        ],
        [
            JobKind::ModelDeploy.as_str(),
            JobKind::ModelRollback.as_str()
        ]
    );
    assert_eq!(
        ordered(AgentState::ALL, AgentState::as_str),
        words(vocabulary, "/agent_states")
    );
    assert_eq!(
        ordered(Stage::ALL, Stage::as_str),
        words(vocabulary, "/stages")
    );
    assert_eq!(
        ordered(ActivationPolicy::ALL, ActivationPolicy::as_str),
        words(vocabulary, "/activation_policies")
    );
    assert_eq!(
        names(ProbationVerdict::ALL, ProbationVerdict::as_str),
        word_set(vocabulary, &["/probation_verdicts"])
    );
    assert_eq!(
        names(WaitingReason::ALL, WaitingReason::as_str),
        word_set(vocabulary, &["/waiting_reasons"])
    );

    let terminal: Vec<AgentState> = AgentState::ALL
        .iter()
        .copied()
        .filter(|s| s.is_terminal())
        .collect();
    assert_eq!(
        names(&terminal, AgentState::as_str),
        word_set(vocabulary, &["/terminal_states"])
    );
    let cancelable: Vec<AgentState> = AgentState::ALL
        .iter()
        .copied()
        .filter(|s| s.is_cancelable())
        .collect();
    assert_eq!(
        names(&cancelable, AgentState::as_str),
        word_set(vocabulary, &["/cancelable_states"])
    );

    let stage_of_state = object(vocabulary, "/stage_of_state");
    for &state in AgentState::ALL {
        assert_eq!(
            state.stage().map(Stage::as_str),
            stage_of_state.get(state.as_str()).and_then(Value::as_str),
            "stage of {state}"
        );
    }
    assert!(
        stage_of_state
            .keys()
            .all(|state| AgentState::ALL.iter().any(|s| s.as_str() == state))
    );

    let groups = object(vocabulary, "/reasons");
    let mut expected_groups = names(Stage::ALL, Stage::as_str);
    expected_groups.insert("common");
    assert_eq!(
        groups.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        expected_groups
    );
    let mut reason_pointers: Vec<String> = groups
        .keys()
        .map(|group| format!("/deploy_vocabulary/reasons/{group}"))
        .collect();
    let added = object(&all, "/ai_page_redesign/deploy/reasons_added");
    reason_pointers.extend(
        added
            .keys()
            .map(|group| format!("/ai_page_redesign/deploy/reasons_added/{group}")),
    );
    let pointers: Vec<&str> = reason_pointers.iter().map(String::as_str).collect();
    let agent_reasons = word_set(&all, &pointers);
    assert_eq!(names(AgentReason::ALL, AgentReason::as_str), agent_reasons);

    let gcs_reasons = word_set(
        &all,
        &[
            "/deploy_vocabulary/gcs_only_reasons",
            "/ai_page_redesign/deploy/gcs_only_reasons_added",
        ],
    );
    assert_eq!(names(GcsReason::ALL, GcsReason::as_str), gcs_reasons);
    assert!(gcs_reasons.is_disjoint(&agent_reasons));

    let gcs_states = word_set(
        &all,
        &[
            "/deploy_vocabulary/gcs_only_states",
            "/ai_page_redesign/deploy/gcs_only_states_added",
        ],
    );
    assert_eq!(names(GcsOnlyState::ALL, GcsOnlyState::as_str), gcs_states);
    assert!(gcs_states.is_disjoint(&names(AgentState::ALL, AgentState::as_str)));

    let mut deploy_refusals = BTreeSet::new();
    let mut transfer_refusals = BTreeSet::new();
    for (route, statuses) in object(vocabulary, "/http_errors") {
        for (status, codes) in statuses.as_object().expect("statuses") {
            for code in codes.as_array().expect("codes") {
                let code = code.as_str().expect("code");
                if route.contains("/ai/transfer/") {
                    let refusal: TransferRefusal = parse(&json!(code));
                    assert_eq!(refusal.http_status().to_string(), *status, "{route} {code}");
                    transfer_refusals.insert(code);
                } else {
                    deploy_refusals.insert(code);
                }
            }
        }
    }
    assert_eq!(
        names(DeployRefusal::ALL, DeployRefusal::as_str),
        deploy_refusals
    );
    assert_eq!(
        names(TransferRefusal::ALL, TransferRefusal::as_str),
        transfer_refusals
    );

    let non_terminal: BTreeSet<&str> = AgentState::ALL
        .iter()
        .filter(|state| !state.is_terminal())
        .map(|state| state.as_str())
        .collect();
    let edges = object(vocabulary, "/transitions");
    assert_eq!(edges.len(), JobKind::ALL.len());
    for &kind in JobKind::ALL {
        for (source, target) in transitions(&all, kind) {
            assert!(
                non_terminal.contains(source.as_str()),
                "{kind}: {source} -> {target}"
            );
            let _: AgentState = parse(&json!(target));
        }
    }
    let recovery = object(vocabulary, "/recovery");
    assert_eq!(
        recovery.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        non_terminal
    );
}

fn deploy_request(all: &Value, ticket: &str) -> DeployRequest {
    let request = &all["deploy_request"]["request"];
    DeployRequest {
        schema: DeploySchema::V1,
        request_id: parse(at(request, "/request_id")),
        kind: DeployKind::ModelDeploy,
        vehicle_id: 200,
        workload: str_at(request, "/workload").to_owned(),
        release_digest: RELEASE_DIGEST.to_owned(),
        blob_sha256: BLOB_SHA256.to_owned(),
        blob_size: u64_at(request, "/blob_size"),
        approval_state: ApprovalState::Approved,
        rollout_id: ROLLOUT_ID.to_owned(),
        source: DeploySource::new(
            &format!("{}/", str_at(request, "/source/base_url")),
            Ticket::try_from(ticket.to_owned()).expect("ticket"),
            BLOB_SHA256,
            RELEASE_DIGEST,
            str_at(request, "/source/release_sha256").to_owned(),
            u64_at(request, "/source/release_size"),
        ),
        policy: DeployPolicy {
            activation: ActivationPolicy::WhenReady,
            download: DownloadPolicy {
                allow_armed: false,
                max_kbps: 0,
            },
        },
    }
}

#[test]
fn ai_vectors_deploy_request() {
    let all = vectors();
    let section = &all["deploy_request"];
    assert_eq!(object(&all, "/deploy_request").len(), 10);
    let wire = &section["request"];
    let ticket = str_at(wire, "/source/ticket");
    let ticket_alt = str_at(section, "/ticket_alt");

    let built = deploy_request(&all, ticket);
    assert_eq!(&to_json(&built), wire);
    assert_eq!(parse::<DeployRequest>(wire), built);
    assert_eq!(
        built.release_digest,
        str_at(&all, "/release/release_digest")
    );
    assert!(format!("{built:?}").contains("Ticket(..)") && !format!("{built:?}").contains(ticket));

    let mut view = to_json(&built);
    view["source"]
        .as_object_mut()
        .expect("source")
        .remove("ticket");
    assert_eq!(
        canonical_json(&view).expect("canonical"),
        str_at(section, "/idempotency_canonical_json")
    );
    let digest = str_at(section, "/idempotency_digest");
    for request in [&built, &deploy_request(&all, ticket_alt)] {
        assert_eq!(
            request.idempotency_digest().expect("digest").to_string(),
            digest
        );
    }
    let mut install_only = built.clone();
    install_only.policy.activation = ActivationPolicy::InstallOnly;
    let install_only = install_only
        .idempotency_digest()
        .expect("digest")
        .to_string();
    assert_eq!(
        install_only,
        str_at(section, "/idempotency_digest_install_only")
    );
    assert_ne!(install_only, digest);

    for (text, sha) in [
        (ticket, str_at(section, "/ticket_sha256")),
        (ticket_alt, str_at(section, "/ticket_alt_sha256")),
    ] {
        let ticket = Ticket::try_from(text.to_owned()).expect("ticket");
        assert_eq!(ticket.expose().len(), 43);
        assert_eq!(ticket.sha256_hex(), sha);
    }
    assert!(Ticket::try_from(format!("{ticket}=")).is_err());
    assert!(Ticket::try_from(ticket.replace('t', "+")).is_err());

    assert_eq!(
        str_at(section, "/request_id_pattern"),
        "^[A-Za-z0-9._:-]{8,128}$"
    );
    for id in [
        "gcs-0192f5a47c1e7b3a9d104e5f6a7b8c9d",
        "abcdefgh",
        &"a".repeat(128),
    ] {
        assert!(RequestId::try_from(id.to_owned()).is_ok(), "{id}");
    }
    for id in ["abcdefg", "gcs job 200", "gcs/job/200", &"a".repeat(129)] {
        assert!(RequestId::try_from(id.to_owned()).is_err(), "{id}");
    }

    let rollback = &section["rollback_request"];
    let built_rollback = RollbackRequest {
        schema: DeploySchema::V1,
        request_id: parse(at(rollback, "/request_id")),
        kind: RollbackKind::ModelRollback,
        vehicle_id: 200,
        workload: "camera.detection".to_owned(),
        policy: None,
    };
    assert_eq!(&to_json(&built_rollback), rollback);
    assert_eq!(parse::<RollbackRequest>(rollback), built_rollback);

    let mut extra = wire.clone();
    extra["colour"] = json!("red");
    assert!(
        serde_json::from_value::<DeployRequest>(extra).is_err(),
        "the agent refuses unknown keys"
    );
    let mut rollback_kind = wire.clone();
    rollback_kind["kind"] = json!("model_rollback");
    assert!(serde_json::from_value::<DeployRequest>(rollback_kind).is_err());

    for url in [
        str_at(wire, "/source/base_url"),
        str_at(section, "/real_vehicle_base_url_example"),
    ] {
        let rest = url.strip_prefix("http://").expect("http base url");
        assert!(
            !rest.contains('/') && rest.rsplit_once(':').is_some(),
            "{url} is host:port"
        );
    }
}

fn check_job_status(all: &Value, name: &str, sample: &Value, added_fields: &[&str]) {
    let status: DeployJobStatus = parse(sample);
    let state = status
        .state
        .known()
        .unwrap_or_else(|| panic!("{name}: state"));
    let stage = status
        .stage
        .known()
        .unwrap_or_else(|| panic!("{name}: stage"));
    if let Some(expected) = state.stage() {
        assert_eq!(stage, expected, "{name}: stage follows state");
    }
    if let Some(reason) = &status.reason {
        assert!(reason.known().is_some(), "{name}: reason");
    }
    if let Some(waiting) = &status.waiting_reason {
        assert!(waiting.known().is_some(), "{name}: waiting_reason");
    }
    let terminal = words(all, "/deploy_vocabulary/terminal_states");
    assert_eq!(
        state.is_terminal(),
        terminal.contains(&state.as_str()),
        "{name}"
    );

    let path: Vec<&str> = status
        .history
        .iter()
        .map(|row| word(&row.state, AgentState::as_str))
        .collect();
    assert_eq!(path.first(), Some(&"accepted"), "{name}");
    assert_eq!(path.last(), Some(&state.as_str()), "{name}");
    let edges = transitions(all, status.kind);
    for pair in path.windows(2) {
        let edge = (pair[0].to_owned(), pair[1].to_owned());
        assert!(edges.contains(&edge), "{name}: {} -> {}", pair[0], pair[1]);
    }
    if let Some(probation) = &status.probation {
        let probation_reasons = words(all, "/deploy_vocabulary/reasons/probation");
        if let Some(reason) = &probation.reason {
            assert!(
                probation_reasons.contains(&word(reason, AgentReason::as_str)),
                "{name}"
            );
        }
    }

    let mut expected = sample.clone();
    for field in added_fields {
        expected
            .as_object_mut()
            .expect("status")
            .entry(*field)
            .or_insert(Value::Null);
    }
    assert_same_json(&to_json(&status), &expected, name);
}

const JOB_STATUS_FIELDS_ADDED: [&str; 3] = ["test", "engine", "log_tail"];

#[test]
fn ai_vectors_deploy_job_status() {
    let all = vectors();
    let samples = object(&all, "/deploy_job_status");
    assert_eq!(samples.len(), 7);
    for (name, sample) in samples {
        check_job_status(&all, name, sample, &JOB_STATUS_FIELDS_ADDED);
    }
    let pending: DeployJobStatus = parse(&samples["pending_commit"]);
    assert_eq!(pending.state, Word::Known(AgentState::PendingCommit));
    let reverted: DeployJobStatus = parse(&samples["reverted"]);
    assert_eq!(
        reverted.reason,
        Some(Word::Known(AgentReason::FpsBelowFloor))
    );
    let waiting: DeployJobStatus = parse(&samples["staged_waiting"]);
    assert_eq!(
        waiting.waiting_reason,
        Some(Word::Known(WaitingReason::FlightStateUnknown))
    );

    let mut newer = samples["probation"].clone();
    newer["state"] = json!("thawing");
    newer["reason"] = json!("cosmic_rays");
    newer["added_later"] = json!(true);
    let newer: DeployJobStatus = parse(&newer);
    assert_eq!(newer.state, Word::Unknown("thawing".to_owned()));
    assert_eq!(newer.reason, Some(Word::Unknown("cosmic_rays".to_owned())));
}

#[test]
fn ai_vectors_probation_report() {
    let all = vectors();
    let section = &all["probation_report"];
    let rule = object(section, "/rule");
    assert_eq!(rule.len(), 12);
    assert_eq!(
        str_at(section, "/rule/duration_s"),
        "min(60, max(30, ceil(30 + 20 / max_hz)))"
    );
    assert_eq!(
        str_at(section, "/rule/fps_floor"),
        "max(0.5, 0.25 * max_hz)"
    );
    assert_eq!(
        str_at(section, "/rule/rss_growth_limit_mb"),
        "max(64, 0.10 * rss_at_5s_mb)"
    );

    let durations = array(section, "/duration_cases");
    assert_eq!(durations.len(), 6);
    for case in durations {
        let hz = at(case, "/max_hz").as_f64().expect("max_hz");
        let duration = (30.0 + 20.0 / hz).ceil().clamp(30.0, 60.0);
        assert_eq!(at(case, "/duration_s").as_f64(), Some(duration), "{case}");
        assert_eq!(
            at(case, "/fps_floor").as_f64(),
            Some(f64::max(0.5, 0.25 * hz)),
            "{case}"
        );
    }
    let rss = array(section, "/rss_cases");
    assert_eq!(rss.len(), 4);
    for case in rss {
        let at_5s = at(case, "/rss_at_5s_mb").as_f64().expect("rss");
        assert_eq!(
            at(case, "/growth_limit_mb").as_f64(),
            Some(f64::max(64.0, 0.10 * at_5s)),
            "{case}"
        );
    }

    let probation_reasons = words(&all, "/deploy_vocabulary/reasons/probation");
    for (name, verdict) in [
        ("passed", ProbationVerdict::Passed),
        ("failed", ProbationVerdict::Failed),
    ] {
        let sample = &section[name];
        let report: ProbationReport = parse(sample);
        assert_eq!(report.verdict, Some(verdict));
        assert_eq!(report.duration_s, 34);
        assert_eq!(report.fps_floor, 1.25);
        if let Some(reason) = &report.reason {
            assert!(probation_reasons.contains(&word(reason, AgentReason::as_str)));
        }
        assert_same_json(&to_json(&report), sample, name);
    }
    let failed: ProbationReport = parse(&section["failed"]);
    assert_eq!(failed.reason, Some(Word::Known(AgentReason::FpsBelowFloor)));
    assert_eq!(failed.fps_p50, Some(0.4));
}

fn body_error(why: &str) -> TaskProfileError {
    match why {
        "score_threshold above 1" => TaskProfileError::ScoreThreshold,
        "top_k 0" | "top_k above 300" => TaskProfileError::TopK,
        "max_hz below 0.2" | "max_hz above 30" => TaskProfileError::MaxHz,
        "tracking before phase 4" => TaskProfileError::Tracking,
        "roi outside the frame" => TaskProfileError::Roi,
        "roi and regions together" => TaskProfileError::RoiAndRegions,
        "nine regions" => TaskProfileError::TooManyRegions,
        "two points" | "thirty-three points" => TaskProfileError::RegionPoints,
        "coordinate above 1" => TaskProfileError::RegionCoordinate,
        other => panic!("no expected error for {other:?}"),
    }
}

fn check_invalid_bodies(cases: &[Value]) {
    for case in cases {
        let why = str_at(case, "/why");
        let error = TaskProfileBody::parse(at(case, "/body").clone()).expect_err(why);
        match why {
            "unknown key" | "unknown mode" => {
                assert!(
                    matches!(error, TaskProfileError::Shape(_)),
                    "{why}: {error:?}"
                );
            }
            _ => assert_eq!(error, body_error(why), "{why}"),
        }
        assert!(serde_json::from_value::<TaskProfileBody>(at(case, "/body").clone()).is_err());
    }
}

#[test]
fn ai_vectors_task_profile() {
    let all = vectors();
    let section = &all["task_profile"];
    assert_eq!(object(&all, "/task_profile").len(), 10);

    let ai: AiSection = parse(at(section, "/config_section/ai"));
    let profile = ai.task_profile.as_ref().expect("task profile");
    assert_eq!(profile.profile_id, PROFILE_ID);
    assert_eq!(profile.revision, 7);
    assert_eq!(&to_json(profile), at(section, "/rendered_file"));
    assert_eq!(&to_json(&ai), at(section, "/config_section/ai"));
    assert_eq!(
        canonical_json(profile).expect("canonical"),
        str_at(section, "/rendered_file_canonical_json")
    );
    let default: AiSection = parse(at(section, "/config_section_default/ai"));
    assert_eq!(default.task_profile, None);

    let valid = array(section, "/valid_bodies");
    assert_eq!(valid.len(), 4);
    for body in valid {
        let parsed =
            TaskProfileBody::parse(body.clone()).unwrap_or_else(|error| panic!("{error}: {body}"));
        assert_eq!(&to_json(&parsed), body);
    }
    let invalid = array(section, "/invalid_bodies");
    assert_eq!(invalid.len(), 8);
    check_invalid_bodies(invalid);

    let ranges = &section["ranges"];
    let pair = |pointer: &str| {
        (
            at(ranges, &format!("{pointer}/0")).as_f64(),
            at(ranges, &format!("{pointer}/1")).as_f64(),
        )
    };
    assert_eq!(
        pair("/score_threshold"),
        (Some(*SCORE_THRESHOLD.start()), Some(*SCORE_THRESHOLD.end()))
    );
    assert_eq!(
        pair("/top_k"),
        (
            Some(f64::from(*TOP_K.start())),
            Some(f64::from(*TOP_K.end()))
        )
    );
    assert_eq!(
        pair("/nms_iou"),
        (Some(*NMS_IOU.start()), Some(*NMS_IOU.end()))
    );
    assert_eq!(
        pair("/max_hz"),
        (Some(*MAX_HZ.start()), Some(*MAX_HZ.end()))
    );
    assert_eq!(
        pair("/roi_component"),
        (
            Some(*FRAME_COORDINATE.start()),
            Some(*FRAME_COORDINATE.end())
        )
    );
    assert_eq!(u64_at(ranges, "/revision_min"), u64::from(REVISION_MIN));

    assert_eq!(words(section, "/gcs_owned_paths"), [TASK_PROFILE_PATH]);
    assert_eq!(
        str_at(section, "/armed_apply_exception_prefix"),
        ARMED_APPLY_EXCEPTION_PREFIX
    );
    assert!(TASK_PROFILE_PATH.starts_with(ARMED_APPLY_EXCEPTION_PREFIX));

    assert!(serde_json::from_value::<AiSection>(json!({ "task_profile": null, "x": 1 })).is_err());
    let rendered = at(section, "/rendered_file");
    let mut bad_id = rendered.clone();
    bad_id["profile_id"] = json!("not-a-uuid");
    assert_eq!(TaskProfile::parse(bad_id), Err(TaskProfileError::ProfileId));
    let mut bad_revision = rendered.clone();
    bad_revision["revision"] = json!(0);
    assert_eq!(
        TaskProfile::parse(bad_revision),
        Err(TaskProfileError::Revision)
    );
    let mut no_roi = at(section, "/valid_bodies/0").clone();
    no_roi.as_object_mut().expect("body").remove("roi");
    assert!(
        matches!(
            TaskProfileBody::parse(no_roi),
            Err(TaskProfileError::Shape(_))
        ),
        "roi is required even when null"
    );
    let mut empty_classes = at(section, "/valid_bodies/0").clone();
    empty_classes["classes"] = json!([]);
    assert_eq!(
        TaskProfileBody::parse(empty_classes),
        Err(TaskProfileError::Classes)
    );
}

#[test]
fn ai_vectors_capabilities_phase2() {
    let all = vectors();
    let section = &all["capabilities_phase2"];
    assert_eq!(object(&all, "/capabilities_phase2").len(), 6);
    for word in words(section, "/capability_words_added") {
        let _: AiCapability = parse(&json!(word));
    }
    assert_eq!(
        names(CommitState::ALL, CommitState::as_str),
        word_set(section, &["/commit_states"])
    );

    let raw_runtime = object(section, "/blocks/ai/workloads/camera.detection/runtime");
    for field in words(section, "/runtime_fields_added") {
        assert!(raw_runtime.contains_key(field), "{field}");
    }
    let raw_slot = object(
        section,
        "/blocks/ai/workloads/camera.detection/slots/active",
    );
    for field in words(section, "/slot_fields_added") {
        assert!(raw_slot.contains_key(field), "{field}");
    }
    for field in words(section, "/ai_fields_added") {
        assert!(object(section, "/blocks/ai").contains_key(field), "{field}");
    }

    let report: CapabilityReport = parse(at(section, "/blocks"));
    let ai = report.ai.as_ref().expect("ai");
    assert_eq!(
        ai.deploy,
        Some(AiDeployBlock {
            version: Some(1),
            active_job_id: None,
        })
    );
    let workload = &ai.workloads["camera.detection"];
    let active = workload.slots.active.as_ref().expect("active");
    assert_eq!(active.rollout_id.as_deref(), Some(ROLLOUT_ID));
    let runtime = workload.runtime.as_ref().expect("runtime");
    assert_eq!(runtime.profile_revision, Some(7));
    assert_eq!(runtime.rss_mb, Some(815.0));
    assert_eq!(runtime.self_test, Some(passed_self_test()));
    assert_eq!(
        (runtime.published_total, runtime.boxes_total),
        (Some(5210), Some(3312))
    );
    assert_no_redesign_fields(&report);
}

fn passed_self_test() -> SelfTest {
    SelfTest {
        passed: Some(true),
        detail: Some("1/1 boxes matched".to_owned()),
    }
}

fn some(text: &str) -> Option<String> {
    Some(text.to_owned())
}

fn redesign_report() -> CapabilityReport {
    let engine = RuntimeEngine {
        backend: some("onnxruntime"),
        provider: some("cpu"),
        precision: some("fp32"),
        version: some("1.20.1"),
        cached: None,
    };
    let runtime = WorkloadRuntime {
        state: Some(RuntimeState::Running),
        fps: Some(4.8),
        latency_ms_p50: Some(180.0),
        latency_ms_p95: Some(240.0),
        dropped_frames: Some(12),
        restarts: Some(0),
        last_error: None,
        stream_id: some("vehicle-200"),
        stream_epoch: Some(3),
        profile_revision: Some(7),
        rss_mb: Some(815.0),
        self_test: Some(passed_self_test()),
        published_total: Some(5210),
        boxes_total: Some(3312),
        enabled: Some(true),
        disabled_by: None,
        loading_phase: None,
        dropped_ratio_10m: Some(serde_json::from_value(json!(0.004)).expect("ratio")),
        process_starts_24h: Some(1),
        engine: Some(engine),
        profile_id: some(PROFILE_ID),
    };
    let active = Slot {
        release_digest: RELEASE_DIGEST.to_owned(),
        blob_sha256: some(BLOB_SHA256),
        model_id: some("dx.human-detector"),
        version: some("1.4.2"),
        backend: some("onnxruntime"),
        provider: some("CPUExecutionProvider"),
        precision: some("fp32"),
        engine_key: None,
        installed_at: some("2026-09-22T01:02:03Z"),
        test: Some(passed_self_test()),
        rollout_id: some(ROLLOUT_ID),
    };
    let workload = Workload {
        commit_state: Some(CommitState::Committed),
        slots: Slots {
            active: Some(active),
            previous: None,
            staging: None,
        },
        runtime: Some(runtime),
    };
    CapabilityReport {
        words: None,
        compute: Some(Compute {
            board: some("x86_64 (simulated)"),
            machine: some("x86_64"),
            os: some("Debian GNU/Linux 12 (bookworm)"),
            memory_mb: Some(15872),
            jetpack: None,
            l4t: None,
            cuda: None,
            tensorrt: None,
            gpu: None,
            memory_used_mb: Some(3120),
            gpu_temp_c: None,
        }),
        ai: Some(AiBlock {
            schema_version: Some(1),
            runtime_version: some("0.1.0"),
            simulated: Some(true),
            backends: Some(vec![AiBackend {
                name: "onnxruntime".to_owned(),
                version: some("1.20.1"),
                providers: vec!["CPUExecutionProvider".to_owned()],
                precisions: vec!["fp32".to_owned()],
            }]),
            contracts: vec!["dx-detection-v1".to_owned()],
            adapters: vec!["rfdetr-v1".to_owned(), "yolo-v8".to_owned()],
            storage: Some(AiStorage {
                free_mb: Some(40960),
                used_mb: Some(118),
                total_mb: Some(61440),
            }),
            workloads: BTreeMap::from([("camera.detection".to_owned(), workload)]),
            deploy: Some(AiDeployBlock {
                version: Some(1),
                active_job_id: None,
            }),
            engine_cache: vec![EngineCacheEntry {
                blob_sha256: BLOB_SHA256.to_owned(),
                precision: some("fp16"),
                build_s: Some(412.5),
            }],
        }),
        video: Video::Relay(Some(VideoRelay {
            port: Some(8554),
            path: some("vehicle-200"),
            stream_epoch: Some(3),
        })),
    }
}

fn runtime_with(blocks: &Value, runtime: &Value) -> WorkloadRuntime {
    let mut ai = blocks["ai"].clone();
    ai["workloads"]["camera.detection"]["runtime"] = runtime.clone();
    let report: CapabilityReport = parse(&json!({ "ai": ai }));
    let ai = report.ai.expect("ai");
    ai.workloads["camera.detection"]
        .runtime
        .clone()
        .expect("runtime")
}

#[test]
fn ai_vectors_ai_page_redesign() {
    let all = vectors();
    let section = &all["ai_page_redesign"];
    assert_eq!(object(&all, "/ai_page_redesign").len(), 12);

    assert_eq!(
        names(AiCapability::ALL, AiCapability::as_str),
        word_set(
            &all,
            &[
                "/capabilities_phase2/capability_words_added",
                "/ai_page_redesign/capability_words_added"
            ]
        )
    );

    let blocks = at(section, "/blocks");
    assert_eq!(parse::<CapabilityReport>(blocks), redesign_report());
    for (list, pointer) in [
        (
            "/runtime_fields_added",
            "/blocks/ai/workloads/camera.detection/runtime",
        ),
        ("/compute_fields_added", "/blocks/compute"),
        ("/storage_fields_added", "/blocks/ai/storage"),
        ("/ai_fields_added", "/blocks/ai"),
    ] {
        for field in words(section, list) {
            assert!(object(section, pointer).contains_key(field), "{field}");
        }
    }
    let mut out_of_range = blocks.clone();
    out_of_range["ai"]["workloads"]["camera.detection"]["runtime"]["dropped_ratio_10m"] =
        json!(4.0);
    let runtime = runtime_with(
        &out_of_range,
        &out_of_range["ai"]["workloads"]["camera.detection"]["runtime"],
    );
    assert_eq!(
        runtime.dropped_ratio_10m, None,
        "a ratio outside [0, 1] is unknown"
    );

    let examples = object(section, "/runtime_examples");
    assert_eq!(examples.len(), 3);
    for (name, example) in examples {
        let runtime = runtime_with(blocks, example);
        match name.as_str() {
            "disabled_by_operator" => {
                assert_eq!(
                    (runtime.state, runtime.enabled),
                    (Some(RuntimeState::Disabled), Some(false))
                );
                assert_eq!(runtime.alive(), Some(false));
                let by = runtime.disabled_by.expect("disabled_by");
                assert_eq!(by.source, Some(DisabledBySource::Control));
                let actor = by.actor.expect("actor");
                assert_eq!(
                    actor.id.as_deref(),
                    Some("0192f5a4-2222-7abc-8def-0123456789ab")
                );
                assert_eq!(
                    actor.name.as_deref(),
                    at(example, "/disabled_by/actor/name").as_str()
                );
                assert_eq!(
                    by.reason.as_deref(),
                    at(example, "/disabled_by/reason").as_str()
                );
                assert_eq!(by.at.as_deref(), Some("2026-10-01T02:03:04Z"));
                assert_eq!(runtime.fps, None);
            }
            "disabled_by_env" => {
                let by = runtime.disabled_by.expect("disabled_by");
                assert_eq!(by.source, Some(DisabledBySource::Env));
                assert_eq!((by.actor, by.at, by.reason), (None, None, None));
            }
            "building_engine" => {
                assert_eq!(runtime.state, Some(RuntimeState::Starting));
                assert_eq!(runtime.loading_phase, Some(LoadingPhase::BuildingEngine));
                let engine = runtime.engine.expect("engine");
                assert_eq!(
                    (engine.backend.as_deref(), engine.cached),
                    (Some("tensorrt"), Some(false))
                );
            }
            other => panic!("unexpected runtime example {other}"),
        }
    }
    assert_eq!(
        names(LoadingPhase::ALL, LoadingPhase::as_str),
        word_set(section, &["/loading_phases"])
    );

    check_ai_control(&section["ai_control"]);
    check_ai_logs(&section["ai_logs"]);
    check_redesign_deploy(&all, &section["deploy"]);
    check_task_profile_regions(&all, &section["task_profile_regions"]);
}

fn control_request(request: &Value) -> Result<AiControlRequest, ControlRequestError> {
    AiControlRequest::new(
        at(request, "/enabled").as_bool().expect("enabled"),
        str_at(request, "/actor/id").to_owned(),
        str_at(request, "/actor/name").to_owned(),
        at(request, "/reason").as_str().map(str::to_owned),
        parse(at(request, "/request_id")),
    )
}

fn check_ai_control(control: &Value) {
    assert_eq!(object(control, "").len(), 10);
    assert_eq!(
        str_at(control, "/route"),
        "PUT /api/v1/ai/workloads/{workload}/enabled"
    );
    for name in ["/request_off", "/request_on"] {
        let request = at(control, name);
        assert_eq!(&to_json(&control_request(request).expect(name)), request);
    }
    let off: AiControlResponse = parse(at(control, "/response_off"));
    assert_eq!((off.enabled, off.forced_by_env), (Some(false), false));
    assert_eq!(off.request_id.as_deref(), Some("gcs-ai-control-0001"));
    let forced: AiControlResponse = parse(at(control, "/response_on_forced_by_env"));
    assert_eq!((forced.enabled, forced.forced_by_env), (Some(true), true));
    assert_eq!(forced.workload.as_deref(), Some("camera.detection"));
    assert_eq!(forced.changed_at.as_deref(), Some("2026-10-01T02:05:00Z"));

    let limits = &control["limits"];
    assert_eq!(u64_at(limits, "/actor_id_max"), ACTOR_ID_MAX as u64);
    assert_eq!(u64_at(limits, "/actor_name_max"), ACTOR_NAME_MAX as u64);
    assert_eq!(u64_at(limits, "/reason_max"), REASON_MAX as u64);
    assert_eq!(
        str_at(control, "/request_id_pattern"),
        "^[A-Za-z0-9._:-]{8,128}$"
    );

    let base = at(control, "/request_off");
    let with = |pointer: &str, value: Value| {
        let mut request = base.clone();
        *request.pointer_mut(pointer).expect("field") = value;
        control_request(&request)
    };
    let korean = |count: usize| json!("가".repeat(count));
    assert!(with("/actor/id", json!("i".repeat(ACTOR_ID_MAX))).is_ok());
    assert_eq!(
        with("/actor/id", json!("i".repeat(ACTOR_ID_MAX + 1))).err(),
        Some(ControlRequestError::ActorId)
    );
    assert!(
        with("/actor/name", korean(ACTOR_NAME_MAX)).is_ok(),
        "limits count characters"
    );
    assert_eq!(
        with("/actor/name", korean(ACTOR_NAME_MAX + 1)).err(),
        Some(ControlRequestError::ActorName)
    );
    assert_eq!(
        with("/actor/name", json!("  ")).err(),
        Some(ControlRequestError::ActorName)
    );
    assert!(with("/reason", korean(REASON_MAX)).is_ok());
    assert_eq!(
        with("/reason", korean(REASON_MAX + 1)).err(),
        Some(ControlRequestError::Reason)
    );
    assert_eq!(
        with("/reason", json!("line\nbreak")).err(),
        Some(ControlRequestError::Reason)
    );
    assert!(with("/reason", Value::Null).is_ok());

    let refusals = word_set(
        control,
        &["/http_errors/409", "/http_errors/422", "/http_errors/503"],
    );
    assert_eq!(object(control, "/http_errors").len(), 3);
    assert_eq!(names(ControlRefusal::ALL, ControlRefusal::as_str), refusals);
    assert_eq!(
        names(DisabledBySource::ALL, DisabledBySource::as_str),
        word_set(control, &["/disabled_by_sources"])
    );
}

fn check_ai_logs(logs: &Value) {
    assert_eq!(object(logs, "").len(), 8);
    assert_eq!(str_at(logs, "/route"), "GET /api/v1/ai/logs");
    let lines = u16::try_from(u64_at(logs, "/query/lines")).expect("lines");
    let query = AiLogsQuery::new(str_at(logs, "/query/workload").to_owned(), lines).expect("query");
    assert_eq!(&to_json(&query), at(logs, "/query"));
    assert_eq!(
        u64_at(logs, "/default_lines"),
        u64::from(AI_LOGS_DEFAULT_LINES)
    );
    assert_eq!(u64_at(logs, "/max_lines"), u64::from(AI_LOGS_MAX_LINES));
    assert!(AiLogsQuery::new("camera.detection".to_owned(), AI_LOGS_MAX_LINES).is_ok());
    assert!(AiLogsQuery::new("camera.detection".to_owned(), AI_LOGS_MAX_LINES + 1).is_err());
    assert!(AiLogsQuery::new("camera.detection".to_owned(), 0).is_err());

    let response: AiLogsResponse = parse(at(logs, "/response"));
    assert_eq!(response.lines, words(logs, "/response/lines"));
    assert!(!response.truncated);
    assert_eq!(response.workload.as_deref(), Some("camera.detection"));
    let ragged: AiLogsResponse = parse(&json!({ "lines": ["a", 7, "b"], "truncated": "yes" }));
    assert_eq!(
        (ragged.lines, ragged.truncated),
        (vec!["a".to_owned(), "b".to_owned()], false)
    );

    assert_eq!(object(logs, "/http_errors").len(), 1);
    assert_eq!(
        names(LogsRefusal::ALL, LogsRefusal::as_str),
        word_set(logs, &["/http_errors/422"])
    );
}

fn check_redesign_deploy(all: &Value, deploy: &Value) {
    assert_eq!(object(deploy, "").len(), 14);
    let stages = names(Stage::ALL, Stage::as_str);
    for (stage, added) in object(deploy, "/reasons_added") {
        assert!(stages.contains(stage.as_str()), "{stage}");
        let base = words(all, &format!("/deploy_vocabulary/reasons/{stage}"));
        for reason in added.as_array().expect("reasons") {
            let reason: AgentReason = parse(reason);
            assert!(!base.contains(&reason.as_str()), "{reason} is new");
        }
    }
    assert_eq!(
        words(deploy, "/job_status_fields_added"),
        JOB_STATUS_FIELDS_ADDED
    );
    assert_eq!(
        ordered(TestItemKey::ALL, TestItemKey::as_str),
        words(deploy, "/test_item_keys")
    );
    assert_eq!(
        names(TestItemState::ALL, TestItemState::as_str),
        word_set(deploy, &["/test_item_states"])
    );
    assert_eq!(
        u64_at(deploy, "/log_tail_max_lines"),
        LOG_TAIL_MAX_LINES as u64
    );
    assert_eq!(
        u64_at(deploy, "/log_tail_max_bytes"),
        LOG_TAIL_MAX_BYTES as u64
    );

    let samples = object(deploy, "/job_status");
    assert_eq!(samples.len(), 4);
    for (name, sample) in samples {
        check_job_status(all, name, sample, &[]);
        let status: DeployJobStatus = parse(sample);
        if let Some(tail) = &status.log_tail {
            assert!(
                tail.len() <= LOG_TAIL_MAX_LINES && tail.join("\n").len() <= LOG_TAIL_MAX_BYTES,
                "{name}"
            );
        }
        if let Some(test) = &status.test {
            assert_eq!(
                test.items.iter().map(|item| item.key).collect::<Vec<_>>(),
                TestItemKey::ALL,
                "{name}"
            );
            assert_eq!(test.total as usize, test.items.len(), "{name}");
        }
    }
    let rollback: DeployJobStatus = parse(&samples["rollback_waiting_ground"]);
    assert_eq!(rollback.kind, JobKind::ModelRollback);
    assert_eq!(
        rollback.waiting_reason,
        Some(Word::Known(WaitingReason::VehicleArmed))
    );
    let denied: DeployJobStatus = parse(&samples["failed_store_write_denied"]);
    assert_eq!(
        denied.reason,
        Some(Word::Known(AgentReason::StoreWriteDenied))
    );

    assert_eq!(
        names(RollbackWhen::ALL, RollbackWhen::as_str),
        word_set(deploy, &["/rollback_policy_when"])
    );
    let when_ready = at(deploy, "/rollback_request_when_ready");
    let built = RollbackRequest {
        schema: DeploySchema::V1,
        request_id: parse(at(when_ready, "/request_id")),
        kind: RollbackKind::ModelRollback,
        vehicle_id: 200,
        workload: "camera.detection".to_owned(),
        policy: Some(RollbackPolicy {
            when: RollbackWhen::WhenReady,
        }),
    };
    assert_eq!(&to_json(&built), when_ready);
    assert_eq!(parse::<RollbackRequest>(when_ready), built);

    for (state, restart) in object(deploy, "/rollback_recovery") {
        let _: AgentState = parse(&json!(state));
        let _: AgentState = parse(restart);
    }
    assert_eq!(
        names(GcsJobKind::ALL, GcsJobKind::as_str),
        word_set(deploy, &["/gcs_only_job_kinds"])
    );
    assert!(
        names(GcsJobKind::ALL, GcsJobKind::as_str)
            .is_disjoint(&names(JobKind::ALL, JobKind::as_str))
    );
}

fn check_task_profile_regions(all: &Value, regions: &Value) {
    assert_eq!(object(regions, "").len(), 8);
    assert_eq!(u64_at(regions, "/limits/max_regions"), MAX_REGIONS as u64);
    assert_eq!(
        u64_at(regions, "/limits/points_per_region/0"),
        *REGION_POINTS.start() as u64
    );
    assert_eq!(
        u64_at(regions, "/limits/points_per_region/1"),
        *REGION_POINTS.end() as u64
    );
    assert_eq!(
        at(regions, "/limits/coordinate/0").as_f64(),
        Some(*FRAME_COORDINATE.start())
    );
    assert_eq!(
        at(regions, "/limits/coordinate/1").as_f64(),
        Some(*FRAME_COORDINATE.end())
    );
    assert_eq!(
        names(RegionMode::ALL, RegionMode::as_str),
        word_set(regions, &["/modes"])
    );

    let valid = array(regions, "/valid_bodies");
    assert_eq!(valid.len(), 5);
    for body in valid {
        let parsed =
            TaskProfileBody::parse(body.clone()).unwrap_or_else(|error| panic!("{error}: {body}"));
        let mut expected = body.clone();
        if parsed.regions.is_none() {
            expected.as_object_mut().expect("body").remove("regions");
        }
        assert_eq!(to_json(&parsed), expected, "no regions leaves the key out");
    }
    let empty =
        TaskProfileBody::parse(at(regions, "/valid_bodies/2").clone()).expect("empty regions");
    assert_eq!(empty.regions, None);

    let invalid = array(regions, "/invalid_bodies");
    assert_eq!(invalid.len(), 6);
    check_invalid_bodies(invalid);

    for name in ["/rendered_without_regions", "/rendered_with_regions"] {
        let rendered = at(regions, name);
        assert_eq!(
            &to_json(&TaskProfile::parse(rendered.clone()).expect(name)),
            rendered
        );
    }
    assert_eq!(
        at(regions, "/rendered_without_regions"),
        at(all, "/task_profile/rendered_file")
    );

    let cases = array(regions, "/filter_cases");
    assert_eq!(cases.len(), 12);
    for case in cases {
        let mut body = at(all, "/task_profile/rendered_file/body").clone();
        body["regions"] = at(case, "/regions").clone();
        let why = str_at(case, "/why");
        TaskProfileBody::parse(body).unwrap_or_else(|error| panic!("{why}: {error}"));
    }
}
