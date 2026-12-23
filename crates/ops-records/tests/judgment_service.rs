//! The judgment service and its capture adapter (spec REC-13, REC-14), the frozen rows of design
//! G6-09: S1 to S16 and R5. The engine is the real one behind a hook that counts, holds and
//! panics; every ordering comes from that hook, the guard's ask count or a ready message.

mod support;

use std::collections::BTreeSet;
use std::time::Duration;

use axum::http::StatusCode;
use catalog_api::Shutter as ShutterKind;
use ops_records::archive_io::{FlownPlanAnswer, FlownUpload};
use ops_records::index::{Holding, SortieKey};
use ops_records::judgment::inputs::{JudgmentInputs, Reflight};
use ops_records::judgment::material::SortieMaterial;
use ops_records::judgment::service::ReadyState;
use serde_json::{Value, json};
use support::captures::{ARMED_FC, MS, S, camera, fc_stamp, mapping_camera};
use support::judgment::*;
use support::{Gcs, Options, gcs_with};

const HOME: (f64, f64) = (37.5, 127.0);

async fn gcs() -> Gcs {
    gcs_with(Options {
        filler: false,
        ..Options::default()
    })
    .await
}

/// A survey sortie `n` of `sysid` over `center` that flew a nadir plan with the mapping camera.
async fn member(gcs: &Gcs, fakes: &Fakes, n: u32, sysid: u8, center: (f64, f64)) -> SortieKey {
    member_pitched(gcs, fakes, n, sysid, center, -90.0, 6).await
}

async fn member_pitched(
    gcs: &Gcs,
    fakes: &Fakes,
    n: u32,
    sysid: u8,
    center: (f64, f64),
    pitch_deg: f64,
    shutters: u32,
) -> SortieKey {
    fakes.context.set_upload(
        sysid,
        flown(
            survey_plan(center, pitch_deg, &format!("k{n:03}"), 1),
            i64::from(n),
        ),
    );
    hold_survey(gcs, n, sysid, center, shutters, T0).await
}

fn material<'a>(inputs: &'a JudgmentInputs, key: &SortieKey) -> &'a SortieMaterial {
    let wanted = sortie_ref(key);
    &inputs
        .sorties()
        .find(|flight| flight.sortie == wanted)
        .unwrap_or_else(|| panic!("{wanted:?} is a judged sortie"))
        .material
}

fn refusal(answer: &(StatusCode, Value)) -> &Value {
    assert_eq!(
        answer.0,
        StatusCode::OK,
        "a refusal is an answer: {}",
        answer.1
    );
    assert_eq!(answer.1["state"], "refused", "{}", answer.1);
    &answer.1["refusal"]
}

fn names(list: &Value, key: &SortieKey) -> bool {
    list.as_array()
        .is_some_and(|list| list.iter().any(|entry| *entry == key_json(key)))
}

/// Every pose and path sample the engine got is a real place: finite, and never 0/0.
fn no_invented_numbers(inputs: &JudgmentInputs) {
    for flight in inputs.sorties() {
        for shutter in flight.material.shutters() {
            if let Some(pose) = &shutter.pose {
                assert!(
                    pose.lat.is_finite() && pose.lon.is_finite() && pose.alt_rel_m.is_finite(),
                    "a finite pose: {shutter:?}"
                );
                assert!(
                    (pose.lat, pose.lon) != (0.0, 0.0),
                    "no defaulted pose: {shutter:?}"
                );
            }
        }
        for sample in &flight.material.path {
            assert!(
                sample.lat.is_finite() && sample.lon.is_finite(),
                "{sample:?}"
            );
            assert!((sample.lat, sample.lon) != (0.0, 0.0), "{sample:?}");
        }
    }
}

/// S1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn judgment_survives_restart() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let a = member(&gcs, &fakes, 1, 3, HOME).await;
    let judging = start_judging(&gcs, &fakes).await;
    let first = judging.judged(&a).await;
    assert!(is_input_key(&first["input_key"]), "{first}");
    assert_eq!(fakes.engine.calls(), 1);

    let fakes = judging.stop().await;
    let gcs = gcs.restart().await;
    let fakes = Fakes {
        engine: Default::default(),
        ..fakes
    };
    let judging = start_judging(&gcs, &fakes).await;
    let again = judging.judged(&a).await;
    assert_eq!(again["input_key"], first["input_key"]);
    assert_eq!(again["judgment"], first["judgment"], "the same body");
    assert_eq!(again["computed_at_ms"], first["computed_at_ms"]);
    assert_eq!(
        fakes.engine.calls(),
        0,
        "answered from the cache file, not computed again"
    );
}

/// S2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_input_recomputes() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let a = member(&gcs, &fakes, 1, 3, HOME).await;
    let mut judging = start_judging(&gcs, &fakes).await;
    let mut keys = vec![judging.judged(&a).await["input_key"].clone()];
    let mut changed = async |judging: &Judging, what: &str| {
        let before = fakes.engine.calls();
        let answer = judging.judged(&a).await;
        assert_eq!(
            fakes.engine.calls(),
            before + 1,
            "{what}: the engine runs for the new inputs"
        );
        assert!(
            !keys.contains(&answer["input_key"]),
            "{what}: a new input key, not a stored one: {answer}"
        );
        keys.push(answer["input_key"].clone());
        let calls = fakes.engine.calls();
        assert_eq!(judging.judged(&a).await["input_key"], answer["input_key"]);
        assert_eq!(
            fakes.engine.calls(),
            calls,
            "{what}: the new answer is stored"
        );
    };

    let mut revised = mapping_camera();
    revised.revision = 2;
    fakes.context.set_cameras(3, Some(vec![revised]));
    changed(&judging, "camera revision").await;

    let r = hold_survey(&gcs, 2, 4, HOME, 4, T0 + 1).await;
    fakes
        .context
        .set_upload(4, flown(survey_plan(HOME, -90.0, "k-re", 1), 2));
    fakes.reflights.link(&r, &a);
    changed(&judging, "a new reinspection flight").await;

    fakes.terrain.set_sources("dem-2");
    changed(&judging, "terrain sources").await;

    reindex(&gcs, &a, T0 + 2).await;
    changed(&judging, "member indexed again").await;

    let fakes_after = judging.stop().await;
    fakes_after.engine.set_version("hook-2");
    judging = start_judging_with(&gcs, &fakes_after, |_| {}).await;
    changed(&judging, "engine version").await;
}

/// S3.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_inputs_compute_once() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    member(&gcs, &fakes, 1, 3, HOME).await;
    let judging = start_judging(&gcs, &fakes).await;
    fakes
        .context
        .set_upload(4, flown(survey_plan(HOME, -90.0, "k002", 1), 2));
    let a = hold_survey(&gcs, 2, 4, HOME, 6, T0 + 1000).await;

    fakes.engine.hold();
    let first = judging.get_detached(&a);
    fakes.engine.entered(1).await;
    let second = judging.get_detached(&a);
    (judging.service.waker())();
    fakes.engine.release();
    let (first, second) = (first.await.unwrap(), second.await.unwrap());
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(second.0, StatusCode::OK, "{}", second.1);
    assert_eq!(first.1["state"], "judged", "{}", first.1);
    assert_eq!(first.1, second.1, "both requests get the one body");
    assert_eq!(
        fakes.engine.calls(),
        1,
        "two requests and a prefetch, one run"
    );
}

/// S4.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_then_ready_frame() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let a = member(&gcs, &fakes, 1, 3, HOME).await;
    let mut judging =
        start_judging_with(&gcs, &fakes, |parts| parts.answer_wait = Duration::ZERO).await;

    fakes.engine.hold();
    let (status, pending) = judging.get(&a).await;
    assert_eq!(status, StatusCode::OK, "{pending}");
    assert_eq!(pending["state"], "pending", "{pending}");
    assert!(is_input_key(&pending["input_key"]), "{pending}");
    assert!(pending["started_at_ms"].is_i64(), "{pending}");

    fakes.engine.release();
    let ready = judging.ready_for(&[&a]).await;
    assert_eq!(json!(ready.input_key), pending["input_key"]);
    assert_eq!(ready.state, ReadyState::Judged);
    let judged = judging.judged(&a).await;
    assert_eq!(judged["input_key"], pending["input_key"]);
    assert_eq!(fakes.engine.calls(), 1);
}

/// S5.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failure_retries_once_never_cached() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let a = member(&gcs, &fakes, 1, 3, HOME).await;
    let b = member(&gcs, &fakes, 2, 4, HOME).await;
    let mut judging = start_judging(&gcs, &fakes).await;

    fakes.engine.panic_from_now(true);
    let (status, failed) = judging.get(&a).await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    assert_eq!(
        failed["state"], "failed",
        "never pass, never cannot_judge: {failed}"
    );
    assert_eq!(failed["retried"], false, "{failed}");
    assert!(is_input_key(&failed["input_key"]), "{failed}");
    let ready = judging.ready_for(&[&a]).await;
    assert_eq!(ready.state, ReadyState::Failed);
    assert_eq!(json!(ready.input_key), failed["input_key"]);
    assert_eq!(fakes.engine.calls(), 1);

    let (_, retried) = judging.get(&a).await;
    assert_eq!(retried["state"], "failed", "{retried}");
    assert_eq!(retried["retried"], true, "{retried}");
    assert_eq!(fakes.engine.calls(), 2, "the next request retried once");
    let (_, again) = judging.get(&a).await;
    assert_eq!(again["retried"], true, "{again}");
    assert_eq!(fakes.engine.calls(), 2, "no third run for the same key");

    fakes.engine.panic_from_now(false);
    let (_, still) = judging.get(&a).await;
    assert_eq!(still["state"], "failed", "until the key changes: {still}");
    assert_eq!(fakes.engine.calls(), 2);
    assert!(
        !stored_keys(&judging.cache)
            .await
            .contains(&failed["input_key"].as_str().unwrap().to_owned()),
        "a failure is never stored"
    );

    judging.judged(&b).await;
    assert_eq!(
        fakes.engine.calls(),
        3,
        "the process keeps serving after a panic"
    );

    reindex(&gcs, &a, T0 + 1).await;
    let judged = judging.judged(&a).await;
    assert_ne!(judged["input_key"], failed["input_key"]);
    assert_eq!(fakes.engine.calls(), 4);
}

/// S6.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_unknown_is_not_cached() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let a = member(&gcs, &fakes, 1, 3, HOME).await;
    let b = member(&gcs, &fakes, 2, 4, HOME).await;
    let c = member(&gcs, &fakes, 3, 5, HOME).await;
    let judging = start_judging(&gcs, &fakes).await;
    let calls = || fakes.engine.calls();

    fakes.terrain.set_offline(true);
    judging.judged(&a).await;
    assert!(
        fakes.engine.last_for(&a).ground.is_none(),
        "a grid with an offline cell is no ground"
    );
    judging.judged(&a).await;
    assert_eq!(calls(), 2, "an answer with offline terrain is not stored");
    fakes.terrain.set_offline(false);
    judging.judged(&a).await;
    assert_eq!(calls(), 3, "after recovery the next request computes");
    assert!(
        fakes.engine.last_for(&a).ground.is_some(),
        "with the ground"
    );
    judging.judged(&a).await;
    assert_eq!(calls(), 3, "and that answer is stored");

    fakes.context.set_upload(
        4,
        FlownUpload {
            plan: FlownPlanAnswer::Unavailable,
            upload_id: None,
        },
    );
    judging.judged(&b).await;
    assert!(fakes.engine.last_for(&b).units[0].plan.is_none());
    judging.judged(&b).await;
    assert_eq!(calls(), 5, "an unavailable live upload is not stored");
    fakes
        .context
        .set_upload(4, flown(survey_plan(HOME, -90.0, "k002", 1), 2));
    judging.judged(&b).await;
    assert_eq!(calls(), 6);
    assert!(
        fakes.engine.last_for(&b).units[0].plan.is_some(),
        "with the plan"
    );
    judging.judged(&b).await;
    assert_eq!(calls(), 6);

    fakes.context.set_cameras(5, None);
    judging.judged(&c).await;
    assert!(
        fakes.engine.last_for(&c).units[0].camera.is_none(),
        "no mount known: no camera, no default"
    );
    judging.judged(&c).await;
    assert_eq!(
        calls(),
        7,
        "a vehicle without a known mount is a permanent unknown"
    );

    let source = gcs_with(Options {
        filler: false,
        seed: support::SEED_B,
        ..Options::default()
    })
    .await;
    *source.context.plan.lock().unwrap() = FlownPlanAnswer::Unavailable;
    let d = hold_sortie(
        &source,
        &sortie_id(4),
        3,
        &survey_dir(HOME, 6, 6),
        Holding::All,
        T0,
    )
    .await;
    import_into(&source, &gcs, &[&d]).await;
    fakes.context.set_upload(
        3,
        FlownUpload {
            plan: FlownPlanAnswer::Unavailable,
            upload_id: None,
        },
    );
    judging.judged(&d).await;
    judging.judged(&d).await;
    assert_eq!(
        calls(),
        8,
        "an imported sortie whose context came unavailable is stored, and this GCS's live port is \
         not asked for it"
    );
}

/// S7.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retrieval_end_prefetches_sortie_and_root() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let o = member(&gcs, &fakes, 1, 3, HOME).await;
    let mut judging = start_judging(&gcs, &fakes).await;
    assert_eq!(fakes.engine.calls(), 0, "a start queues no backlog");

    fakes
        .context
        .set_upload(4, flown(survey_plan(HOME, -90.0, "k-reinspect", 2), 21));
    let r = hold_survey(&gcs, 2, 4, HOME, 4, T0 + 1000).await;
    fakes.reflights.link(&r, &o);
    (judging.service.waker())();

    let frames = judging.ready_each(&[&r, &o]).await;
    for key in [&r, &o] {
        assert_eq!(frames[key].state, ReadyState::Judged);
    }
    assert_eq!(fakes.engine.calls(), 2, "the flight and its root");
    assert_eq!(fakes.engine.last_for(&r).root(), sortie_ref(&o));
    let reflights = fakes
        .engine
        .last_for(&o)
        .reflights
        .expect("the root is judged with its reinspection flights");
    assert!(
        reflights
            .flights
            .iter()
            .any(|flight| matches!(flight, Reflight::Read(read) if read.sortie == sortie_ref(&r))),
        "{reflights:?}"
    );

    for key in [&r, &o] {
        let answer = judging.judged(key).await;
        assert_eq!(answer["input_key"], json!(frames[key].input_key));
    }
    assert_eq!(
        fakes.engine.calls(),
        2,
        "both requests hit the prefetched rows"
    );
}

/// S8.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_waits_for_background_defer() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let x = member(&gcs, &fakes, 1, 3, HOME).await;
    let mut judging = start_judging(&gcs, &fakes).await;

    fakes.guard.block();
    let r1 = hold_survey(&gcs, 2, 4, HOME, 4, T0 + 1000).await;
    let asked = fakes.guard.asks();
    (judging.service.waker())();
    tokio::select! {
        () = fakes.guard.asked_beyond(asked) => {}
        () = fakes.engine.entered(1) => {}
    }
    assert_eq!(
        fakes.engine.calls(),
        0,
        "no prefetch starts while BackgroundDefer blocks"
    );
    judging.judged(&x).await;
    assert_eq!(
        fakes.engine.calls(),
        1,
        "a request still computes on demand"
    );
    fakes.guard.clear();
    judging.ready_for(&[&r1]).await;
    assert_eq!(
        fakes.engine.calls(),
        2,
        "the prefetch starts once the guard clears"
    );

    fakes.engine.hold();
    let r2 = hold_survey(&gcs, 3, 5, HOME, 4, T0 + 2000).await;
    (judging.service.waker())();
    fakes.engine.entered(3).await;
    fakes.guard.block();
    let asked = fakes.guard.asks();
    let r3 = hold_survey(&gcs, 4, 6, HOME, 4, T0 + 3000).await;
    (judging.service.waker())();
    fakes.engine.release();
    judging.ready_for(&[&r2]).await;
    tokio::select! {
        () = fakes.guard.asked_beyond(asked) => {}
        () = fakes.engine.entered(4) => {}
    }
    assert_eq!(
        fakes.engine.calls(),
        3,
        "the running prefetch finished; the queued one waits for the guard"
    );
    fakes.guard.clear();
    judging.ready_for(&[&r3]).await;
    assert_eq!(fakes.engine.calls(), 4);
}

/// S9.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_change_mid_compute_discards() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let a = member(&gcs, &fakes, 1, 3, HOME).await;
    let b = member(&gcs, &fakes, 2, 4, HOME).await;
    let c = member(&gcs, &fakes, 3, 5, HOME).await;
    let x = member(&gcs, &fakes, 4, 6, HOME).await;
    let mut judging = start_judging(&gcs, &fakes).await;

    fakes.engine.hold();
    let first = judging.get_detached(&a);
    fakes.engine.entered(1).await;
    reindex(&gcs, &a, T0 + 1000).await;
    fakes.engine.release();
    let (status, answer) = first.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    let now = judging.judged(&a).await;
    assert_eq!(fakes.engine.calls(), 2, "computed again for the new stamps");
    assert_eq!(
        keys_naming(&judging.cache, &a).await,
        vec![now["input_key"].as_str().unwrap().to_owned()],
        "only the answer for the current stamps is stored"
    );
    let frame = judging.ready_for(&[&a]).await;
    assert_eq!(
        json!(frame.input_key),
        now["input_key"],
        "the discarded computation sent no ready message"
    );

    let before = fakes.engine.calls();
    fakes.terrain.change_sources_after_next_grid();
    judging.judged(&b).await;
    let settled = judging.judged(&b).await;
    assert_eq!(
        fakes.engine.calls(),
        before + 2,
        "a body computed while the terrain sources changed is not stored"
    );
    judging.judged(&b).await;
    assert_eq!(fakes.engine.calls(), before + 2, "the settled answer is");
    assert_eq!(
        keys_naming(&judging.cache, &b).await,
        vec![settled["input_key"].as_str().unwrap().to_owned()]
    );

    let before = fakes.engine.calls();
    fakes.engine.hold();
    let pending = judging.get_detached(&c);
    fakes.engine.entered(before + 1).await;
    unhold(&gcs, &c).await;
    fakes.engine.release();
    let (status, answer) = pending.await.unwrap();
    assert!(!status.is_server_error(), "{status} {answer}");
    let (status, gone) = judging.get(&c).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{gone}");
    assert_eq!(gone["error"]["code"], "sortie_not_held", "{gone}");
    assert!(keys_naming(&judging.cache, &c).await.is_empty());
    judging.judged(&x).await;
    let frames = judging.ready_until(&[&x]).await;
    assert!(
        frames.iter().all(|frame| frame
            .sorties
            .iter()
            .all(|s| s.sortie_id != c.sortie.as_str())),
        "no ready message for the deleted sortie: {frames:?}"
    );
}

/// S10.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_sortie_rows_forgotten_undeferred() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let a = member(&gcs, &fakes, 1, 3, HOME).await;
    let b = member(&gcs, &fakes, 2, 4, moved(HOME, 0.0, 80.0)).await;
    let c = member(&gcs, &fakes, 3, 5, moved(HOME, 0.0, 160.0)).await;
    let judging = start_judging(&gcs, &fakes).await;
    let own = judging.judged(&a).await["input_key"].clone();
    let other = judging.judged(&c).await["input_key"].clone();
    let (status, group) = judging.group(&[&a, &b]).await;
    assert_eq!(status, StatusCode::OK, "{group}");
    assert_eq!(group["state"], "judged", "{group}");
    assert_eq!(
        keys_naming(&judging.cache, &a).await.len(),
        2,
        "its own row and the group's"
    );

    fakes.guard.block();
    unhold(&gcs, &a).await;
    judging.service.reconcile().await.unwrap();
    assert!(
        keys_naming(&judging.cache, &a).await.is_empty(),
        "forgotten while BackgroundDefer blocks"
    );
    let stored = stored_keys(&judging.cache).await;
    for gone in [&own, &group["input_key"]] {
        assert!(
            !stored.contains(&gone.as_str().unwrap().to_owned()),
            "{gone} {stored:?}"
        );
    }
    assert!(
        stored.contains(&other.as_str().unwrap().to_owned()),
        "rows of held sorties stay: {stored:?}"
    );
}

/// S11.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_service_refusals() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let a = member(&gcs, &fakes, 1, 3, HOME).await;
    let no_plan = hold_survey(&gcs, 2, 4, moved(HOME, 0.0, 50.0), 6, T0).await;
    let no_camera = member(&gcs, &fakes, 3, 5, moved(HOME, 0.0, 100.0)).await;
    fakes.context.set_cameras(5, None);
    let far = member(&gcs, &fakes, 4, 6, moved(HOME, 0.0, 3000.0)).await;
    let oblique = member_pitched(&gcs, &fakes, 5, 7, HOME, -45.0, 6).await;
    let p1 = member_pitched(&gcs, &fakes, 6, 8, HOME, -90.0, 4001).await;
    let p2 = member_pitched(&gcs, &fakes, 7, 9, HOME, -90.0, 4001).await;
    let mut many = Vec::new();
    for n in 0..13u8 {
        many.push(
            member(
                &gcs,
                &fakes,
                20 + u32::from(n),
                20 + n,
                moved(HOME, 0.0, 10.0 * f64::from(n)),
            )
            .await,
        );
    }
    let mut chain = Vec::new();
    for n in 0..12u8 {
        chain.push(
            member(
                &gcs,
                &fakes,
                40 + u32::from(n),
                40 + n,
                moved(HOME, 0.0, 480.0 * f64::from(n)),
            )
            .await,
        );
    }
    let judging = start_judging(&gcs, &fakes).await;

    for chosen in [vec![&a], vec![&a, &a]] {
        assert_eq!(
            *refusal(&judging.group(&chosen).await),
            json!({"kind": "group_too_small", "minimum": 2})
        );
    }
    let thirteen: Vec<&SortieKey> = many.iter().collect();
    assert_eq!(
        *refusal(&judging.group(&thirteen).await),
        json!({"kind": "group_too_large", "limit": 12, "count": 13})
    );
    let mut with_unplanned = thirteen.clone();
    with_unplanned[12] = &no_plan;
    assert_eq!(
        refusal(&judging.group(&with_unplanned).await)["kind"],
        "group_too_large",
        "the first failing check wins"
    );

    let unplanned = judging.group(&[&a, &no_plan]).await;
    assert_eq!(
        *refusal(&unplanned),
        json!({"kind": "group_member_without_plan", "sorties": [key_json(&no_plan)]})
    );
    assert_eq!(
        refusal(&judging.group(&[&no_camera, &no_plan]).await)["kind"],
        "group_member_without_plan",
        "before the camera check"
    );
    assert_eq!(
        *refusal(&judging.group(&[&a, &no_camera]).await),
        json!({"kind": "group_member_without_camera", "sorties": [key_json(&no_camera)]})
    );
    assert_eq!(
        *refusal(&judging.group(&[&p1, &p2]).await),
        json!({"kind": "group_too_many_photos", "limit": 8000, "count": 8002})
    );
    let apart = judging.group(&[&a, &far]).await;
    let apart = refusal(&apart);
    assert_eq!(apart["kind"], "group_not_connected", "{apart}");
    assert!(names(&apart["sorties"], &far), "{apart}");
    let row: Vec<&SortieKey> = chain.iter().collect();
    let wide = judging.group(&row).await;
    let wide = refusal(&wide);
    assert_eq!(wide["kind"], "group_too_wide", "{wide}");
    assert_eq!(wide["limit_m"], 5000.0, "{wide}");
    assert!(wide["extent_m"].as_f64().unwrap() > 5000.0, "{wide}");
    let mixed = judging.group(&[&a, &oblique]).await;
    let mixed = refusal(&mixed);
    assert_eq!(mixed["kind"], "group_oblique_mixed_with_nadir", "{mixed}");
    assert!(names(&mixed["sorties"], &oblique), "{mixed}");

    assert_eq!(fakes.engine.calls(), 0, "a refused group runs no judgment");
    assert!(
        stored_keys(&judging.cache).await.is_empty(),
        "nor stores one"
    );
}

/// S12.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_key_is_sorted_set() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let a = member(&gcs, &fakes, 1, 3, HOME).await;
    let b = member(&gcs, &fakes, 2, 4, moved(HOME, 0.0, 80.0)).await;
    let c = member(&gcs, &fakes, 3, 5, moved(HOME, 0.0, 160.0)).await;
    let judging = start_judging(&gcs, &fakes).await;

    let (status, first) = judging.group(&[&a, &b, &c]).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["state"], "judged", "{first}");
    let (status, second) = judging.group(&[&c, &a, &b, &a]).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(
        second["input_key"], first["input_key"],
        "the key of the sorted set"
    );
    assert_eq!(fakes.engine.calls(), 1, "one computation");
    let key = first["input_key"].as_str().unwrap();
    let mut expected: Vec<(String, String)> = [&a, &b, &c]
        .iter()
        .map(|key| {
            (
                key.device.as_str().to_owned(),
                key.sortie.as_str().to_owned(),
            )
        })
        .collect();
    expected.sort();
    assert_eq!(
        members_of(&judging.cache, key).await,
        expected,
        "one row, three members"
    );
    for answer in [&first, &second] {
        let members: Vec<(String, String)> = answer["members"]
            .as_array()
            .unwrap_or_else(|| panic!("members: {answer}"))
            .iter()
            .map(|m| {
                (
                    m["device_id"].as_str().unwrap().to_owned(),
                    m["sortie_id"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            members.len(),
            3,
            "a member named twice is one member: {answer}"
        );
        let mut sorted = members.clone();
        sorted.sort();
        assert_eq!(sorted, expected, "{answer}");
    }
}

/// S13.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unheld_photos_stay_shutters() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    fakes
        .context
        .set_upload(3, flown(survey_plan(HOME, -90.0, "k001", 1), 1));
    let dir = survey_dir(HOME, 10, 6);
    let key = hold_sortie(&gcs, &sortie_id(1), 3, &dir, Holding::Some, T0).await;
    let judging = start_judging(&gcs, &fakes).await;
    judging.judged(&key).await;

    let inputs = fakes.engine.last_for(&key);
    let m = material(&inputs, &key);
    let shutters = m.shutters.as_ref().expect("the shutters are placed");
    assert_eq!(
        shutters.iter().map(|s| s.number).collect::<Vec<_>>(),
        (1..=10).collect::<Vec<_>>(),
        "every shutter of events.jsonl, none dropped"
    );
    let pairing = m.photo_pairing.as_ref().expect("the bundle holds photos");
    assert_eq!(pairing.paired.len(), 6, "{pairing:?}");
    let held: BTreeSet<String> = (1..=6).map(|n| format!("photos/{n:05}.jpg")).collect();
    assert!(
        pairing.paired.iter().all(|(_, path)| held.contains(path)),
        "only held files pair: {pairing:?}"
    );
    let mut missing = pairing.shutters_without_photo.clone();
    missing.sort_unstable();
    assert_eq!(
        missing,
        vec![7, 8, 9, 10],
        "the unheld photos are marked missing"
    );
    assert_eq!(m.capture_file_total, Some(6));
    no_invented_numbers(&inputs);
}

/// S14.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adapter_keeps_unknown_unknown() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    fakes
        .context
        .set_upload(3, flown(survey_plan(HOME, -90.0, "k001", 1), 1));
    let mut dir = survey_dir(HOME, 6, 6);
    for (i, seq) in [7u32, 8].into_iter().enumerate() {
        let fc = ARMED_FC + 900 * S + i as u64 * 500 * MS;
        dir.shot(
            fc,
            seq,
            fc_stamp(fc, Some(MS)),
            &format!("photos/{seq:05}.jpg"),
            &support::captures::Exif::exposure_only(),
        );
    }
    let gap = hold_sortie(&gcs, &sortie_id(1), 3, &dir, Holding::All, T0).await;

    fakes.context.set_cameras(4, None);
    let no_camera = member(&gcs, &fakes, 2, 4, HOME).await;

    let mut corrupt = survey_dir(HOME, 0, 0);
    corrupt.put(
        "events.jsonl",
        "events",
        b"\x00\xff{not json\n{\"name\":\n".to_vec(),
    );
    let broken_events = hold_sortie(&gcs, &sortie_id(3), 5, &corrupt, Holding::All, T0).await;

    let source = gcs_with(Options {
        filler: false,
        seed: support::SEED_B,
        ..Options::default()
    })
    .await;
    *source.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    *source.context.plan.lock().unwrap() = FlownPlanAnswer::NoPlan;
    let imported = hold_sortie(
        &source,
        &sortie_id(4),
        3,
        &survey_dir(HOME, 6, 6),
        Holding::All,
        T0,
    )
    .await;
    import_into(&source, &gcs, &[&imported]).await;
    set_stored_captures(&gcs, &imported, "{\"image\": not json\n").await;

    let judging = start_judging(&gcs, &fakes).await;

    judging.judged(&gap).await;
    let inputs = fakes.engine.last_for(&gap);
    let shutters = material(&inputs, &gap).shutters();
    assert_eq!(shutters.len(), 8, "{shutters:?}");
    for seq in [7, 8] {
        let shutter = shutters
            .iter()
            .find(|s| s.seq == Some(i64::from(seq)) || s.number == seq)
            .unwrap_or_else(|| panic!("shutter {seq}: {shutters:?}"));
        assert!(
            shutter.pose.is_none(),
            "no position there, so no pose: {shutter:?}"
        );
    }
    no_invented_numbers(&inputs);

    judging.judged(&no_camera).await;
    let inputs = fakes.engine.last_for(&no_camera);
    assert!(inputs.units[0].camera.is_none(), "no default camera");
    no_invented_numbers(&inputs);

    for key in [&broken_events, &imported] {
        let (status, answer) = judging.get(key).await;
        assert_eq!(status, StatusCode::OK, "no 500 for corrupt input: {answer}");
        assert_eq!(answer["state"], "judged", "{answer}");
        no_invented_numbers(&fakes.engine.last_for(key));
        let calls = fakes.engine.calls();
        judging.judged(key).await;
        assert_eq!(
            fakes.engine.calls(),
            calls,
            "corrupt input is permanent for its generation, so the answer is stored"
        );
    }
}

/// S15.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imported_captures_not_rejoined() {
    let source = gcs_with(Options {
        filler: false,
        seed: support::SEED_B,
        ..Options::default()
    })
    .await;
    *source.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    *source.context.plan.lock().unwrap() = FlownPlanAnswer::NoPlan;
    let key = hold_sortie(
        &source,
        &sortie_id(1),
        3,
        &survey_dir(HOME, 6, 6),
        Holding::All,
        T0,
    )
    .await;
    let gcs = gcs().await;
    import_into(&source, &gcs, &[&key]).await;
    let text = stored_captures(&gcs, &key)
        .await
        .expect("the archive carried capture records");
    let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let edited_lat = first["position"]["lat_deg"].as_f64().unwrap() + 0.001;
    edit_stored_records(&gcs, &key, |at, record| {
        if at == 0 {
            record["position"]["lat_deg"] = json!(edited_lat);
        }
    })
    .await;

    let fakes = Fakes::default();
    let wide = camera(
        "test__wide",
        (0.0132, 0.0088),
        0.0044,
        (5472, 3648),
        ShutterKind::Mechanical,
    );
    fakes.context.set_cameras(3, Some(vec![wide]));
    let judging = start_judging(&gcs, &fakes).await;
    judging.judged(&key).await;

    let inputs = fakes.engine.last_for(&key);
    assert!(
        material(&inputs, &key)
            .shutters()
            .iter()
            .any(|s| s.pose.is_some_and(|p| (p.lat - edited_lat).abs() < 1e-9)),
        "the stored record's position, read verbatim: {:?}",
        material(&inputs, &key).shutters()
    );
    let camera = inputs.units[0]
        .camera
        .as_ref()
        .expect("the camera the archive carried");
    let mapping_hfov = 2.0 * (0.0132f64 / 2.0 / 0.0088).atan().to_degrees();
    assert!(
        (camera.hfov_deg - mapping_hfov).abs() < 0.01,
        "the archived camera, not this GCS's mount: {camera:?}"
    );
}

/// S16.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn world_capture_profile_not_judged() {
    let source = gcs_with(Options {
        filler: false,
        seed: support::SEED_B,
        ..Options::default()
    })
    .await;
    *source.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    *source.context.plan.lock().unwrap() = FlownPlanAnswer::NoPlan;
    let orbit = hold_sortie(
        &source,
        &sortie_id(1),
        3,
        &survey_dir(HOME, 6, 6),
        Holding::All,
        T0,
    )
    .await;
    let facade = hold_sortie(
        &source,
        &sortie_id(2),
        3,
        &survey_dir(HOME, 6, 6),
        Holding::All,
        T0,
    )
    .await;
    let gcs = gcs().await;
    import_into(&source, &gcs, &[&orbit, &facade]).await;
    for (key, profile) in [(&orbit, "orbit"), (&facade, "facade")] {
        edit_stored_records(&gcs, key, |_, record| record["profile"] = json!(profile)).await;
    }

    let fakes = Fakes::default();
    let judging = start_judging(&gcs, &fakes).await;
    for key in [&orbit, &facade] {
        let answer = judging.judged(key).await;
        let judgment = &answer["judgment"];
        let findings = judgment["findings"]
            .as_array()
            .unwrap_or_else(|| panic!("{answer}"));
        assert!(
            findings
                .iter()
                .any(|f| f["verdict"] == "cannot_judge" && f["reason"] == "profile_not_supported"),
            "{judgment}"
        );
        assert_eq!(
            judgment["reshoot_area_total"], 0,
            "no reshoot zone: {judgment}"
        );
        assert!(
            judgment["areas"]
                .as_array()
                .is_none_or(|areas| areas.iter().all(|area| area["verdict"] != "reshoot")),
            "{judgment}"
        );
    }
}

/// R5.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reflight_in_group_fills_root() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let o = member(&gcs, &fakes, 1, 3, HOME).await;
    let x = member(&gcs, &fakes, 2, 4, moved(HOME, 0.0, 80.0)).await;
    let r = member(&gcs, &fakes, 3, 5, HOME).await;
    fakes.reflights.link(&r, &o);
    let judging = start_judging(&gcs, &fakes).await;

    let (status, answer) = judging.group(&[&o, &r, &x]).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["state"], "judged", "{answer}");
    let inputs = fakes.engine.inputs().pop().expect("the group was judged");
    let units: Vec<_> = inputs
        .sorties()
        .map(|flight| flight.sortie.clone())
        .collect();
    assert!(
        !units.contains(&sortie_ref(&r)),
        "a flight is not a plan unit: {units:?}"
    );
    assert!(
        units.contains(&sortie_ref(&o)) && units.contains(&sortie_ref(&x)),
        "{units:?}"
    );
    let reflights = inputs.reflights.expect("the flight fills its root");
    assert!(
        reflights
            .flights
            .iter()
            .any(|flight| matches!(flight, Reflight::Read(read) if read.sortie == sortie_ref(&r))),
        "{reflights:?}"
    );
}
