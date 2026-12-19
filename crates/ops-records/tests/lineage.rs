//! Acceptance tests for `GET /lineage/{kind}/{id}` (design G6-12, rows L1-L3 and L6-L17). Edges
//! are seeded with `simi_store::lineage::link`, as a producer writes them. The vocabulary allows
//! one recorded relation (a mission revision `reinspects` a sortie) and one derived one (a sortie
//! `flew` the revision its flown plan names), so every chain alternates the two. The fake
//! `ContextPort` answers a flown plan per `(sysid, armed_at_ms, disarmed_at_ms)` window and records
//! every window it was asked about.

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ops_api::lineage::LineageNode;
use ops_records::RecordOrigin;
use ops_records::archive_io::FlownPlanAnswer;
use ops_records::index::{self, ArchiveState, EndReason, Holding, IndexedSortie, SortieIndexRow};
use record_api::archive::{Firmware, FlownPlan, PlanSource};
use serde_json::{Value, json};
use simi_store::lineage::{self, NodeKey};
use simi_store::rusqlite::params;
use simi_store::{Durability, StoreError};
use support::*;
use tower::ServiceExt as _;

/// A mission library key.
const K: &str = "0123456789abcdef0123456789abcdef";
const S6: &str = "3-20261208T151500Z";

async fn lineage_gcs() -> Gcs {
    gcs_with(Options {
        filler: false,
        ..Options::default()
    })
    .await
}

/// A GCS whose key is `seed`, so an archive signed with the same seed imports as its own.
async fn gcs_keyed(seed: [u8; 32]) -> Gcs {
    gcs_with(Options {
        filler: false,
        seed,
        ..Options::default()
    })
    .await
}

/// The 32-hex library key numbered `n`.
fn library_key(n: u32) -> String {
    format!("{n:032x}")
}

fn revision(key: &str, revision: u32) -> Value {
    json!({"kind": "mission_revision", "mission_key": key, "revision": revision})
}

fn sortie(id: &str) -> Value {
    json!({"kind": "sortie", "device_id": DEVICE, "sortie_id": id})
}

fn revision_key(key: &str, revision: u32) -> String {
    format!("mission_revision:{key}.{revision}")
}

fn sortie_key(id: &str) -> String {
    format!("sortie:{DEVICE}.{id}")
}

/// A JSON object of `fields`, moved in.
fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(
        fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

fn edge(child: Value, parent: Value, relation: &str, basis: &str, at: Option<i64>) -> Value {
    object([
        ("child", child),
        ("parent", parent),
        ("relation", relation.into()),
        ("basis", basis.into()),
        ("recorded_at_ms", at.into()),
    ])
}

fn ancestor(node: Value, depth: u32) -> Value {
    object([("node", node), ("depth", depth.into())])
}

fn child(node: Value, at: i64) -> Value {
    object([
        ("node", node),
        ("relation", "reinspects".into()),
        ("recorded_at_ms", at.into()),
    ])
}

fn unresolved(node: Value, reason: &str) -> Value {
    object([("node", node), ("reason", reason.into())])
}

/// `values` in one fixed order, for lists whose order the contract leaves open.
fn sorted(values: &Value) -> Vec<Value> {
    let mut values = values
        .as_array()
        .unwrap_or_else(|| panic!("an array: {values}"))
        .clone();
    values.sort_by_key(Value::to_string);
    values
}

/// Records each `(child, parent, relation, recorded_at_ms)` in one transaction.
async fn link(gcs: &Gcs, edges: Vec<(String, String, &'static str, i64)>) {
    gcs.store
        .write(Durability::Normal, move |tx| {
            for (child, parent, relation, at) in &edges {
                let child = NodeKey::parse(child).unwrap_or_else(|| panic!("{child} parses"));
                let parent = NodeKey::parse(parent).unwrap_or_else(|| panic!("{parent} parses"));
                lineage::link(tx, &child, &parent, relation, *at)?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

/// The stored edges whose child is `child`.
async fn stored_parents(gcs: &Gcs, child: String) -> i64 {
    gcs.store
        .read(move |conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT count(*) FROM lineage_parents WHERE child = ?1",
                params![child],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap()
}

fn row(id: &str, sysid: Option<u8>, armed: Option<i64>, disarmed: Option<i64>) -> IndexedSortie {
    IndexedSortie {
        row: SortieIndexRow {
            key: key(id),
            generation: generation(1),
            origin: RecordOrigin::Real,
            sysid: sysid.and_then(ops_api::Sysid::new),
            armed_at_ms: armed,
            disarmed_at_ms: disarmed,
            end: EndReason::Disarm,
            holding: Holding::All,
            archive: ArchiveState::Ok,
        },
        files: Vec::new(),
    }
}

/// Indexes the sorties of this GCS's own vehicles in one transaction, files aside.
async fn own_sorties(gcs: &Gcs, sorties: Vec<IndexedSortie>) {
    gcs.store
        .write(Durability::Normal, move |tx| {
            for sortie in &sorties {
                index::put(tx, sortie, now_ms()).map_err(|error| match error {
                    index::PutError::Store(error) => error,
                    index::PutError::InvalidFile(path) => panic!("{path} is archivable"),
                })?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

/// The armed window of chain sortie `n`, one hour apart so each has its own flown plan.
fn window(n: u32) -> (i64, i64) {
    let armed = ARMED_AT + i64::from(n) * 3_600_000;
    (armed, armed + 600_000)
}

fn plan(source: Option<PlanSource>) -> FlownPlan {
    FlownPlan {
        firmware: Firmware::Ardupilot,
        uploaded_at_ms: ARMED_AT - 60_000,
        source,
        items: Vec::new(),
    }
}

fn flown(key: &str, revision: u32) -> FlownPlanAnswer {
    FlownPlanAnswer::Flown(plan(Some(PlanSource {
        library_key: key.to_owned(),
        revision,
    })))
}

/// Sortie `n` of vehicle 3, armed in [`window`] `n`, whose flown plan is `answer`.
async fn flown_sortie(gcs: &Gcs, id: &str, n: u32, answer: FlownPlanAnswer) {
    let (armed, disarmed) = window(n);
    gcs.context
        .plans
        .lock()
        .unwrap()
        .insert((3, armed, disarmed), answer);
    own_sorties(gcs, vec![row(id, Some(3), Some(armed), Some(disarmed))]).await;
}

fn asked(gcs: &Gcs) -> Vec<(u8, i64, i64)> {
    gcs.context.asked.lock().unwrap().clone()
}

/// `GET /lineage/{path}`, which must answer 200.
async fn lineage_of(gcs: &Gcs, path: &str) -> Value {
    let (status, body) = gcs.call("GET", &format!("/lineage/{path}"), None).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    body
}

/// The sortie id of chain sortie `n`.
fn chain_sortie(n: u32) -> String {
    format!("3-20261209T{n:06}Z")
}

/// Builds `K.1 reinspects S1, S1 flew K.2, K.2 reinspects S2, ...` with `sorties` sorties, so
/// `K.1` has `2 * sorties` ancestors. Returns them nearest first, and every edge.
async fn chain(gcs: &Gcs, sorties: u32) -> (Vec<Value>, Vec<Value>) {
    let mut ancestors = Vec::new();
    let mut edges = Vec::new();
    let mut recorded = Vec::new();
    for n in 1..=sorties {
        let id = chain_sortie(n);
        let at = i64::from(n) * 10;
        recorded.push((revision_key(K, n), sortie_key(&id), "reinspects", at));
        flown_sortie(gcs, &id, n, flown(K, n + 1)).await;
        ancestors.push(ancestor(sortie(&id), 2 * n - 1));
        ancestors.push(ancestor(revision(K, n + 1), 2 * n));
        edges.push(edge(
            revision(K, n),
            sortie(&id),
            "reinspects",
            "recorded",
            Some(at),
        ));
        edges.push(edge(
            sortie(&id),
            revision(K, n + 1),
            "flew",
            "upload_record",
            None,
        ));
    }
    link(gcs, recorded).await;
    (ancestors, edges)
}

async fn exported(gcs: &Gcs, id: &str) -> Vec<u8> {
    let request = Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/export"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "keys": [{"device_id": DEVICE, "sortie_id": id}],
                "media": {"photos": true, "video": true},
            })
            .to_string(),
        ))
        .unwrap();
    let response = gcs.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "export of {id}");
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the export stream ends cleanly")
        .to_vec()
}

/// Imports `archive`, which must answer 200, and returns the signer's trust.
async fn imported(gcs: &Gcs, archive: Vec<u8>, query: &str) -> Value {
    let request = Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/import?{query}"))
        .header("host", "localhost")
        .header("content-type", "application/octet-stream")
        .header("content-length", archive.len().to_string())
        .body(Body::from(archive))
        .unwrap();
    let response = gcs.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer["signer"]["trust"].clone()
}

/// GCS A holds `id` and exports it with `answer` as its flown plan.
async fn archive_of(a: &Gcs, id: &str, answer: FlownPlanAnswer) -> Vec<u8> {
    a.hold(id, 1, &three_files()).await;
    *a.context.plan.lock().unwrap() = answer;
    exported(a, id).await
}

#[tokio::test]
async fn lineage_recursive_depth_10() {
    let gcs = lineage_gcs().await;
    let (ancestors, edges) = chain(&gcs, 5).await;

    let trace = lineage_of(&gcs, &format!("mission_revision/{K}.1")).await;
    assert_eq!(trace["node"], revision(K, 1), "{trace}");
    assert_eq!(
        trace["held"],
        Value::Null,
        "a revision root has no held answer"
    );
    assert_eq!(ancestors.len(), 10);
    assert_eq!(
        trace["ancestors"],
        json!(ancestors),
        "nearest first, depth 1..10"
    );
    assert_eq!(
        sorted(&trace["edges"]),
        sorted(&json!(edges)),
        "the 10 edges"
    );
    assert_eq!(trace["truncated"], false);
    assert_eq!(trace["unresolved"], json!([]));
}

#[tokio::test]
async fn a_chain_past_the_depth_cap_is_truncated() {
    let gcs = lineage_gcs().await;
    let (ancestors, _) = chain(&gcs, 10).await;

    let trace = lineage_of(&gcs, &format!("mission_revision/{K}.1")).await;
    assert_eq!(
        trace["ancestors"],
        json!(ancestors[..16]),
        "the 16 nearest of 20, depth 1..16"
    );
    assert_eq!(trace["truncated"], true, "{trace}");
}

#[tokio::test]
async fn cycles_and_diamonds_list_each_node_once() {
    let gcs = lineage_gcs().await;
    let (a, c) = (library_key(0xa), library_key(0xc));
    // A cycle: a.1 reinspects S1, S1 flew c.1, c.1 reinspects S2, S2 flew a.1.
    flown_sortie(&gcs, S1, 1, flown(&c, 1)).await;
    flown_sortie(&gcs, S2, 2, flown(&a, 1)).await;
    link(
        &gcs,
        vec![
            (revision_key(&a, 1), sortie_key(S1), "reinspects", 10),
            (revision_key(&c, 1), sortie_key(S2), "reinspects", 20),
        ],
    )
    .await;

    let trace = lineage_of(&gcs, &format!("mission_revision/{a}.1")).await;
    assert_eq!(
        trace["ancestors"],
        json!([
            ancestor(sortie(S1), 1),
            ancestor(revision(&c, 1), 2),
            ancestor(sortie(S2), 3),
        ]),
        "the cycle returns, each node once and the start never listed: {trace}"
    );
    let edges = sorted(&trace["edges"]);
    let mut distinct = edges.clone();
    distinct.dedup();
    assert_eq!(distinct, edges, "no edge listed twice");

    // A diamond: d.1 reinspects S3 and S4, and both flew e.1.
    let (d, e) = (library_key(0xd), library_key(0xe));
    flown_sortie(&gcs, S3, 3, flown(&e, 1)).await;
    flown_sortie(&gcs, S4, 4, flown(&e, 1)).await;
    link(
        &gcs,
        vec![
            (revision_key(&d, 1), sortie_key(S3), "reinspects", 30),
            (revision_key(&d, 1), sortie_key(S4), "reinspects", 40),
        ],
    )
    .await;

    let trace = lineage_of(&gcs, &format!("mission_revision/{d}.1")).await;
    assert_eq!(
        sorted(&trace["ancestors"]),
        sorted(&json!([
            ancestor(sortie(S3), 1),
            ancestor(sortie(S4), 1),
            ancestor(revision(&e, 1), 2),
        ])),
        "the shared parent once, at its least depth: {trace}"
    );
    assert_eq!(trace["ancestors"][2], ancestor(revision(&e, 1), 2));
    assert_eq!(
        sorted(&trace["edges"]),
        sorted(&json!([
            edge(
                revision(&d, 1),
                sortie(S3),
                "reinspects",
                "recorded",
                Some(30)
            ),
            edge(
                revision(&d, 1),
                sortie(S4),
                "reinspects",
                "recorded",
                Some(40)
            ),
            edge(sortie(S3), revision(&e, 1), "flew", "upload_record", None),
            edge(sortie(S4), revision(&e, 1), "flew", "upload_record", None),
        ])),
        "both edges into the shared parent"
    );
    assert_eq!(trace["truncated"], false);
}

#[tokio::test]
async fn reinspection_leads_to_sortie_and_flown_plan() {
    let gcs = lineage_gcs().await;
    gcs.hold(S1, 1, &three_files()).await;
    *gcs.context.plan.lock().unwrap() = flown(K, 3);
    let r2 = library_key(2);
    link(
        &gcs,
        vec![(revision_key(&r2, 1), sortie_key(S1), "reinspects", 500)],
    )
    .await;

    let trace = lineage_of(&gcs, &format!("mission_revision/{r2}.1")).await;
    assert_eq!(
        trace["ancestors"],
        json!([ancestor(sortie(S1), 1), ancestor(revision(K, 3), 2)]),
        "reinspection mission, original sortie, original plan: {trace}"
    );
    assert_eq!(
        sorted(&trace["edges"]),
        sorted(&json!([
            edge(
                revision(&r2, 1),
                sortie(S1),
                "reinspects",
                "recorded",
                Some(500)
            ),
            edge(sortie(S1), revision(K, 3), "flew", "upload_record", None),
        ]))
    );
    assert_eq!(trace["unresolved"], json!([]));
    assert_eq!(
        asked(&gcs),
        vec![(3, ARMED_AT, DISARMED_AT)],
        "the port is asked once, for vehicle 3 and the sortie's armed window"
    );
}

#[tokio::test]
async fn an_own_archive_uses_its_archived_plan() {
    let a = gcs_keyed(SEED_A).await;
    let archive = archive_of(&a, S1, flown(K, 3)).await;
    let b = gcs_keyed(SEED_A).await;
    assert_eq!(imported(&b, archive, "").await, "own");
    *b.context.plan.lock().unwrap() = flown(&library_key(9), 9);
    let r2 = library_key(2);
    link(
        &b,
        vec![(revision_key(&r2, 1), sortie_key(S1), "reinspects", 500)],
    )
    .await;

    let trace = lineage_of(&b, &format!("mission_revision/{r2}.1")).await;
    assert_eq!(
        trace["ancestors"],
        json!([ancestor(sortie(S1), 1), ancestor(revision(K, 3), 2)]),
        "{trace}"
    );
    assert_eq!(
        sorted(&trace["edges"]),
        sorted(&json!([
            edge(
                revision(&r2, 1),
                sortie(S1),
                "reinspects",
                "recorded",
                Some(500)
            ),
            edge(sortie(S1), revision(K, 3), "flew", "archive", None),
        ])),
        "the archived plan, not the port's answer"
    );
    assert_eq!(trace["unresolved"], json!([]));
    assert_eq!(asked(&b), Vec::new(), "the port is not asked");
}

#[tokio::test]
async fn an_accepted_archive_plan_is_not_held() {
    let a = gcs_keyed(SEED_A).await;
    let archive = archive_of(&a, S1, flown(K, 3)).await;
    let b = gcs_keyed(SEED_B).await;
    let trust = imported(
        &b,
        archive,
        &format!("accept_signer={}", a.signer.fingerprint()),
    )
    .await;
    assert_eq!(trust, "accepted");
    *b.context.plan.lock().unwrap() = flown(K, 3);
    let r2 = library_key(2);
    link(
        &b,
        vec![(revision_key(&r2, 1), sortie_key(S1), "reinspects", 500)],
    )
    .await;

    let trace = lineage_of(&b, &format!("mission_revision/{r2}.1")).await;
    assert_eq!(
        trace["ancestors"],
        json!([ancestor(sortie(S1), 1)]),
        "another GCS's plan is not held here: {trace}"
    );
    assert_eq!(
        trace["edges"],
        json!([edge(
            revision(&r2, 1),
            sortie(S1),
            "reinspects",
            "recorded",
            Some(500)
        )])
    );
    assert_eq!(
        trace["unresolved"],
        json!([unresolved(sortie(S1), "plan_not_held")])
    );
    assert_eq!(asked(&b), Vec::new(), "the port is not asked");
}

#[tokio::test]
async fn an_unknown_flown_plan_is_unresolved_never_absent() {
    let a = gcs_keyed(SEED_A).await;
    a.hold(S1, 1, &three_files()).await;
    own_sorties(
        &a,
        vec![
            row(S2, None, Some(ARMED_AT), Some(DISARMED_AT)),
            row(S3, Some(3), Some(ARMED_AT), None),
        ],
    )
    .await;
    let unknown = |trace: &Value, id: &str, reason: &str| {
        assert_eq!(trace["held"], true, "{id}: {trace}");
        assert_eq!(trace["ancestors"], json!([]), "{id}: no derived parent");
        assert_eq!(trace["edges"], json!([]), "{id}: no derived edge");
        assert_eq!(
            trace["unresolved"],
            json!([unresolved(sortie(id), reason)]),
            "{id}"
        );
    };

    *a.context.plan.lock().unwrap() = FlownPlanAnswer::Unavailable;
    let path = format!("sortie/{DEVICE}.{S1}");
    unknown(&lineage_of(&a, &path).await, S1, "flown_plan_unavailable");
    // A window the port could be asked about would get a plan; one with a gap must not.
    *a.context.plan.lock().unwrap() = flown(K, 3);
    for id in [S2, S3] {
        let trace = lineage_of(&a, &format!("sortie/{DEVICE}.{id}")).await;
        unknown(&trace, id, "flown_plan_unavailable");
    }
    *a.context.plan.lock().unwrap() = FlownPlanAnswer::Flown(plan(None));
    unknown(&lineage_of(&a, &path).await, S1, "plan_source_unknown");

    *a.context.plan.lock().unwrap() = FlownPlanAnswer::NoPlan;
    let trace_no_plan = lineage_of(&a, &path).await;
    assert_eq!(trace_no_plan["ancestors"], json!([]), "{trace_no_plan}");
    assert_eq!(trace_no_plan["edges"], json!([]));
    assert_eq!(trace_no_plan["unresolved"], json!([]), "no plan is known");

    let b = gcs_keyed(SEED_A).await;
    *b.context.plan.lock().unwrap() = flown(&library_key(9), 9);
    let archives = [
        (S4, flown("NOT-A-LIBRARY-KEY", 3), "plan_source_unknown"),
        (S5, flown(K, 0), "plan_source_unknown"),
        (S6, FlownPlanAnswer::Unavailable, "flown_plan_unavailable"),
    ];
    for (id, answer, reason) in archives {
        let archive = archive_of(&a, id, answer).await;
        assert_eq!(imported(&b, archive, "").await, "own", "{id}");
        let trace = lineage_of(&b, &format!("sortie/{DEVICE}.{id}")).await;
        unknown(&trace, id, reason);
    }
}

#[tokio::test]
async fn a_deleted_sortie_is_skipped_and_named() {
    let gcs = lineage_gcs().await;
    gcs.hold(S1, 1, &three_files()).await;
    *gcs.context.plan.lock().unwrap() = flown(K, 3);
    let r2 = library_key(2);
    link(
        &gcs,
        vec![(revision_key(&r2, 1), sortie_key(S1), "reinspects", 500)],
    )
    .await;
    let (status, deleted) = gcs.delete(S1, json!({"reason": "시험 비행"})).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    gcs.context.asked.lock().unwrap().clear();

    let trace = lineage_of(&gcs, &format!("mission_revision/{r2}.1")).await;
    assert_eq!(
        trace["ancestors"],
        json!([]),
        "the deleted sortie is not listed: {trace}"
    );
    assert_eq!(trace["edges"], json!([]), "nor any edge to it");
    assert_eq!(
        trace["unresolved"],
        json!([unresolved(sortie(S1), "sortie_not_held")])
    );
    assert_eq!(
        asked(&gcs),
        Vec::new(),
        "the walk stops at the deleted sortie"
    );
    assert_eq!(
        stored_parents(&gcs, revision_key(&r2, 1)).await,
        1,
        "the edge row stays"
    );
}

#[tokio::test]
async fn a_sortie_root_shows_its_plan_or_why_not() {
    let gcs = lineage_gcs().await;
    gcs.hold(S1, 1, &three_files()).await;
    *gcs.context.plan.lock().unwrap() = flown(K, 3);

    let trace_held = lineage_of(&gcs, &format!("sortie/{DEVICE}.{S1}")).await;
    assert_eq!(trace_held["node"], sortie(S1));
    assert_eq!(trace_held["held"], true);
    assert_eq!(
        trace_held["ancestors"],
        json!([ancestor(revision(K, 3), 1)]),
        "which revision the sortie flew: {trace_held}"
    );
    assert_eq!(
        trace_held["edges"],
        json!([edge(
            sortie(S1),
            revision(K, 3),
            "flew",
            "upload_record",
            None
        )])
    );
    assert_eq!(trace_held["unresolved"], json!([]));

    let r7 = library_key(7);
    link(
        &gcs,
        vec![(revision_key(&r7, 1), sortie_key(S2), "reinspects", 70)],
    )
    .await;
    gcs.context.asked.lock().unwrap().clear();
    let trace_gone = lineage_of(&gcs, &format!("sortie/{DEVICE}.{S2}")).await;
    assert_eq!(trace_gone["node"], sortie(S2));
    assert_eq!(trace_gone["held"], false, "{trace_gone}");
    assert_eq!(trace_gone["ancestors"], json!([]));
    assert_eq!(trace_gone["edges"], json!([]));
    assert_eq!(
        trace_gone["unresolved"],
        json!([unresolved(sortie(S2), "sortie_not_held")])
    );
    assert_eq!(
        trace_gone["children"],
        json!([child(revision(&r7, 1), 70)]),
        "children are still listed"
    );
    assert_eq!(
        asked(&gcs),
        Vec::new(),
        "a sortie not held is not asked about"
    );
}

#[tokio::test]
async fn children_are_one_recorded_level() {
    let gcs = lineage_gcs().await;
    *gcs.context.plan.lock().unwrap() = FlownPlanAnswer::NoPlan;
    let (r1, r2, r3) = (library_key(1), library_key(2), library_key(3));
    flown_sortie(&gcs, S1, 1, FlownPlanAnswer::NoPlan).await;
    // S2 flew r2, and r3 reinspects S2: r3 is two levels below S1.
    flown_sortie(&gcs, S2, 2, flown(&r2, 1)).await;
    link(
        &gcs,
        vec![
            (revision_key(&r1, 1), sortie_key(S1), "reinspects", 100),
            (revision_key(&r2, 1), sortie_key(S1), "reinspects", 200),
            (revision_key(&r3, 1), sortie_key(S2), "reinspects", 300),
        ],
    )
    .await;

    let trace_one = lineage_of(&gcs, &format!("sortie/{DEVICE}.{S1}")).await;
    assert_eq!(
        trace_one["children"],
        json!([child(revision(&r2, 1), 200), child(revision(&r1, 1), 100)]),
        "direct recorded children, newest first: {trace_one}"
    );
    assert_eq!(trace_one["children_truncated"], false);

    let many: Vec<_> = (1..=201)
        .map(|n| {
            (
                revision_key(&library_key(1000 + n), 1),
                sortie_key(S5),
                "reinspects",
                i64::from(n),
            )
        })
        .collect();
    link(&gcs, many).await;
    let trace_many = lineage_of(&gcs, &format!("sortie/{DEVICE}.{S5}")).await;
    let children = trace_many["children"].as_array().unwrap();
    assert_eq!(children.len(), 200, "{trace_many}");
    assert_eq!(children[0], child(revision(&library_key(1201), 1), 201));
    assert_eq!(
        children[199],
        child(revision(&library_key(1002), 1), 2),
        "the oldest is the one left out"
    );
    assert_eq!(trace_many["children_truncated"], true);
}

#[tokio::test]
async fn the_node_cap_truncates() {
    let gcs = lineage_gcs().await;
    *gcs.context.plan.lock().unwrap() = FlownPlanAnswer::NoPlan;
    let ids: Vec<String> = (1..=300).map(chain_sortie).collect();
    own_sorties(
        &gcs,
        ids.iter()
            .map(|id| row(id, Some(3), Some(ARMED_AT), Some(DISARMED_AT)))
            .collect(),
    )
    .await;
    link(
        &gcs,
        ids.iter()
            .map(|id| (revision_key(K, 1), sortie_key(id), "reinspects", 10))
            .collect(),
    )
    .await;

    let trace = lineage_of(&gcs, &format!("mission_revision/{K}.1")).await;
    let ancestors = sorted(&trace["ancestors"]);
    assert_eq!(ancestors.len(), 256, "256 of 300 listed");
    let mut distinct = ancestors.clone();
    distinct.dedup();
    assert_eq!(distinct.len(), 256, "each listed once");
    assert!(
        ancestors.iter().all(|ancestor| ancestor["depth"] == 1),
        "all are direct parents"
    );
    assert_eq!(trace["truncated"], true);
}

#[tokio::test]
async fn node_spellings_resolve_to_one_node() {
    let gcs = lineage_gcs().await;
    *gcs.context.plan.lock().unwrap() = FlownPlanAnswer::NoPlan;
    gcs.hold(S1, 1, &three_files()).await;
    let folded = LineageNode::parse("sortie", &format!("DX-0123456789abcdef.{S1}"))
        .expect("ops-api parses the other spelling");
    assert_eq!(
        folded.key(),
        sortie_key(S1),
        "ops-api folds to the one spelling"
    );
    let r5 = library_key(5);
    link(
        &gcs,
        vec![(revision_key(&r5, 1), folded.key(), "reinspects", 50)],
    )
    .await;
    link(
        &gcs,
        vec![(revision_key(K, 3), sortie_key(S1), "reinspects", 60)],
    )
    .await;

    let canonical = lineage_of(&gcs, &format!("sortie/{DEVICE}.{S1}")).await;
    assert_eq!(canonical["node"], sortie(S1));
    assert_eq!(
        canonical["children"],
        json!([child(revision(K, 3), 60), child(revision(&r5, 1), 50)]),
        "the edge seeded with ops-api's key is found: {canonical}"
    );
    let other = lineage_of(&gcs, &format!("sortie/DX-0123456789abcdef.{S1}")).await;
    assert_eq!(other, canonical, "another device spelling, the same answer");

    let revision_canonical = lineage_of(&gcs, &format!("mission_revision/{K}.3")).await;
    assert_eq!(revision_canonical["node"], revision(K, 3));
    assert_eq!(
        revision_canonical["ancestors"],
        json!([ancestor(sortie(S1), 1)]),
        "{revision_canonical}"
    );
    for spelling in ["+3", "03"] {
        let other = lineage_of(&gcs, &format!("mission_revision/{K}.{spelling}")).await;
        assert_eq!(other, revision_canonical, "revision {spelling}");
    }
}

#[tokio::test]
async fn malformed_nodes_are_refused() {
    let gcs = lineage_gcs().await;
    let upper = K.to_ascii_uppercase();
    // (kind, id as sent in the path, id as the handler decodes it)
    let malformed = [
        ("plan", format!("{K}.3"), format!("{K}.3")),
        ("mission_revision", K.to_owned(), K.to_owned()),
        ("sortie", DEVICE.to_owned(), DEVICE.to_owned()),
        (
            "mission_revision",
            format!("{upper}.3"),
            format!("{upper}.3"),
        ),
        ("mission_revision", format!("{K}.0"), format!("{K}.0")),
        (
            "mission_revision",
            format!("{K}.4294967296"),
            format!("{K}.4294967296"),
        ),
        (
            "sortie",
            format!("{DEVICE}.3-a%2Fb"),
            format!("{DEVICE}.3-a/b"),
        ),
        (
            "sortie",
            format!("{DEVICE}.3-a:b"),
            format!("{DEVICE}.3-a:b"),
        ),
        ("sortie", format!("con.{S1}"), format!("con.{S1}")),
        ("sortie", format!("{DEVICE}.NUL"), format!("{DEVICE}.NUL")),
    ];
    let refused = async |gcs: &Gcs, what: &str| {
        for (kind, sent, decoded) in &malformed {
            let (status, body) = gcs
                .call("GET", &format!("/lineage/{kind}/{sent}"), None)
                .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{what}: {kind}/{sent}: {body}"
            );
            assert_eq!(
                body["code"], "invalid_lineage_node",
                "{what}: {kind}/{sent}"
            );
            assert_eq!(
                body["params"],
                json!({"kind": kind, "id": decoded}),
                "{what}: {kind}/{sent}"
            );
        }
    };
    refused(&gcs, "store open").await;

    gcs.store.clone().close().await.unwrap();
    refused(&gcs, "store closed, so a read would fail").await;
    let (status, body) = gcs
        .call("GET", &format!("/lineage/mission_revision/{K}.3"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a well-formed node does read the store: {body}"
    );
    assert_eq!(body["code"], "records_unavailable");
}

#[tokio::test]
async fn rows_outside_the_vocabulary_are_unreadable() {
    let cases = [
        (
            "an unknown relation",
            (revision_key(K, 1), sortie_key(S1), "copied"),
            format!("mission_revision/{K}.1"),
        ),
        (
            "reinspects from a sortie",
            (sortie_key(S2), sortie_key(S1), "reinspects"),
            format!("sortie/{DEVICE}.{S2}"),
        ),
        (
            "a recorded flew",
            (sortie_key(S1), revision_key(K, 3), "flew"),
            format!("sortie/{DEVICE}.{S1}"),
        ),
    ];
    for (what, (child, parent, relation), path) in cases {
        let gcs = lineage_gcs().await;
        *gcs.context.plan.lock().unwrap() = flown(K, 3);
        gcs.hold(S1, 1, &three_files()).await;
        gcs.hold(S2, 1, &three_files()).await;
        link(&gcs, vec![(child, parent, relation, 10)]).await;

        let (status, body) = gcs.call("GET", &format!("/lineage/{path}"), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {body}");
        assert_eq!(body["code"], "records_unavailable", "{what}");
    }
}

#[tokio::test]
async fn a_node_without_lineage_is_empty() {
    let gcs = lineage_gcs().await;

    let trace = lineage_of(&gcs, &format!("mission_revision/{K}.3")).await;
    assert_eq!(
        trace,
        json!({
            "node": revision(K, 3),
            "held": null,
            "ancestors": [],
            "truncated": false,
            "edges": [],
            "children": [],
            "children_truncated": false,
            "unresolved": [],
        })
    );
}
