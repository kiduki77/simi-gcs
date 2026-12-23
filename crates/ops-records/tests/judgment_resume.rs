//! Design G6-09 §5 and §6 beyond the frozen rows (verification 1): battery-resume sorties are
//! judged as one plan unit, the registry's RTK entry is part of the input key, and a formation
//! retrieved together has its group judgment prefetched.

mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use ops_api::Sysid;
use ops_records::archive_io::{ArchivedCamera, ContextPort, FlownPlanAnswer, FlownUpload};
use ops_records::index::{
    ArchiveState, EndReason, Holding, IndexedSortie, SortieIndexRow, SortieKey,
};
use ops_records::judgment::inputs::{JudgmentInputs, SortieRef};
use ops_records::judgment::service::{GROUP_MAX, RESUME_CHAIN_MAX, ReadyState};
use serde_json::{Value, json};
use simi_http::BoxFuture;
use support::captures::mapping_camera;
use support::judgment::*;
use support::{ARMED_AT, Gcs, Options, gcs_with, generation, key};

const HOME: (f64, f64) = (37.5, 127.0);
const HOUR_MS: i64 = 3_600_000;
/// Only ends a test whose prefetch never comes; it bounds no speed.
const HANG_GUARD: Duration = Duration::from_secs(300);

async fn gcs() -> Gcs {
    gcs_with(Options {
        filler: false,
        ..Options::default()
    })
    .await
}

/// The uploads each sortie flew, by vehicle and arm time, as `gcs.db` answers them.
#[derive(Default)]
struct ArmedUploads(Mutex<HashMap<(u8, i64), FlownUpload>>);

impl ArmedUploads {
    fn set(&self, sysid: u8, armed_at_ms: i64, upload_id: i64) {
        let plan = survey_plan(HOME, -90.0, &format!("k{upload_id:03}"), 1);
        self.0
            .lock()
            .unwrap()
            .insert((sysid, armed_at_ms), flown(plan, upload_id));
    }

    fn upload(&self, sysid: Sysid, armed_at_ms: i64) -> FlownUpload {
        self.0
            .lock()
            .unwrap()
            .get(&(sysid.get(), armed_at_ms))
            .cloned()
            .unwrap_or(FlownUpload {
                plan: FlownPlanAnswer::NoPlan,
                upload_id: None,
            })
    }
}

impl ContextPort for ArmedUploads {
    fn cameras(&self, _: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>> {
        Box::pin(async { Some(vec![mapping_camera()]) })
    }

    fn flown_plan(&self, sysid: Sysid, armed: i64, _: i64) -> BoxFuture<'_, FlownPlanAnswer> {
        let plan = self.upload(sysid, armed).plan;
        Box::pin(async move { plan })
    }

    fn flown_upload(&self, sysid: Sysid, armed: i64, _: i64) -> BoxFuture<'_, FlownUpload> {
        let upload = self.upload(sysid, armed);
        Box::pin(async move { upload })
    }
}

/// Survey sortie `n` of `sysid` over home, armed at `armed_at_ms` for the usual flight time.
async fn hold_at(gcs: &Gcs, n: u32, sysid: u8, armed_at_ms: i64) -> SortieKey {
    let dir = survey_dir(HOME, 6, 6);
    let key = key(&sortie_id(n));
    dir.write_to(&gcs.generation_dir(&key, 1));
    let row = SortieIndexRow {
        key: key.clone(),
        generation: generation(1),
        origin: ops_records::RecordOrigin::Real,
        sysid: Sysid::new(sysid),
        armed_at_ms: Some(armed_at_ms),
        disarmed_at_ms: Some(armed_at_ms + (DISARMED - ARMED_AT)),
        end: EndReason::Disarm,
        holding: Holding::All,
        archive: ArchiveState::Ok,
    };
    let files = dir.files();
    gcs.put_row(IndexedSortie { row, files }, T0).await;
    key
}

fn unit_sorties(inputs: &JudgmentInputs) -> Vec<Vec<SortieRef>> {
    inputs
        .units
        .iter()
        .map(|unit| unit.sorties.iter().map(|s| s.sortie.clone()).collect())
        .collect()
}

fn note_of<'a>(answer: &'a Value, key: &SortieKey) -> &'a Value {
    answer["members"]
        .as_array()
        .and_then(|members| {
            members.iter().find(|member| {
                member["device_id"] == key.device.as_str()
                    && member["sortie_id"] == key.sortie.as_str()
            })
        })
        .unwrap_or_else(|| panic!("a note for {key:?}: {answer}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn battery_resume_sorties_are_one_plan_unit() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let uploads = Arc::new(ArmedUploads::default());
    // Sortie ids run against arm order: the chain follows arm order.
    let earlier = hold_at(&gcs, 9, 3, ARMED_AT - HOUR_MS).await;
    let first = hold_at(&gcs, 8, 3, ARMED_AT).await;
    let second = hold_at(&gcs, 7, 3, ARMED_AT + HOUR_MS).await;
    let later = hold_at(&gcs, 6, 3, ARMED_AT + 2 * HOUR_MS).await;
    uploads.set(3, ARMED_AT - HOUR_MS, 6);
    uploads.set(3, ARMED_AT, 7);
    uploads.set(3, ARMED_AT + HOUR_MS, 7);
    uploads.set(3, ARMED_AT + 2 * HOUR_MS, 8);
    let other = hold_at(&gcs, 10, 4, ARMED_AT).await;
    uploads.set(4, ARMED_AT, 9);
    let mut long = Vec::new();
    for n in 0..=RESUME_CHAIN_MAX {
        let at = ARMED_AT + HOUR_MS * i64::try_from(n).unwrap();
        long.push(hold_at(&gcs, 30 + u32::try_from(n).unwrap(), 5, at).await);
        uploads.set(5, at, 11);
    }
    let mut many = Vec::new();
    for n in 0..11u8 {
        many.push(hold_at(&gcs, 50 + u32::from(n), 50 + n, ARMED_AT).await);
    }
    let context: Arc<dyn ContextPort> = uploads.clone();
    let judging =
        start_judging_with(&gcs, &fakes, move |parts| parts.ports.context = context).await;

    let chain = vec![sortie_ref(&first), sortie_ref(&second)];
    let of_first = judging.judged(&first).await;
    assert_eq!(
        unit_sorties(&fakes.engine.last_for(&first)),
        vec![chain.clone()],
        "the sortie and the one that resumed its upload, in arm order"
    );
    let of_second = judging.judged(&second).await;
    assert_eq!(
        unit_sorties(&fakes.engine.last_for(&second)),
        vec![chain.clone()]
    );
    assert_ne!(
        of_first["input_key"], of_second["input_key"],
        "each answers for its own sortie"
    );
    for alone in [&earlier, &later] {
        judging.judged(alone).await;
        assert_eq!(
            unit_sorties(&fakes.engine.last_for(alone)),
            vec![vec![sortie_ref(alone)]],
            "another upload is another plan"
        );
    }

    let sixth = &long[RESUME_CHAIN_MAX - 1];
    judging.judged(sixth).await;
    assert_eq!(
        unit_sorties(&fakes.engine.last_for(sixth)),
        vec![
            long[..RESUME_CHAIN_MAX]
                .iter()
                .map(sortie_ref)
                .collect::<Vec<_>>()
        ]
    );
    let seventh = &long[RESUME_CHAIN_MAX];
    judging.judged(seventh).await;
    assert_eq!(
        unit_sorties(&fakes.engine.last_for(seventh)),
        vec![vec![sortie_ref(seventh)]],
        "a sortie beyond the resume chain cap is judged alone"
    );

    let (status, group) = judging.group(&[&first, &other]).await;
    assert_eq!(status, StatusCode::OK, "{group}");
    assert_eq!(group["state"], "judged", "{group}");
    assert_eq!(
        note_of(&group, &first)["expanded_sortie_ids"],
        json!([second.sortie.as_str()]),
        "{group}"
    );
    assert_eq!(note_of(&group, &other)["expanded_sortie_ids"], json!([]));
    let inputs = fakes.engine.inputs().pop().expect("the group was judged");
    assert!(inputs.grouped);
    assert!(
        unit_sorties(&inputs).contains(&chain),
        "the resumed sibling flies in the chosen sortie's unit: {:?}",
        unit_sorties(&inputs)
    );

    let mut twelve: Vec<&SortieKey> = many.iter().collect();
    twelve.push(&first);
    assert_eq!(twelve.len(), GROUP_MAX);
    let (status, refused) = judging.group(&twelve).await;
    assert_eq!(status, StatusCode::OK, "{refused}");
    assert_eq!(
        refused["refusal"],
        json!({"kind": "group_too_large", "limit": GROUP_MAX, "count": GROUP_MAX + 1}),
        "checked again after resume expansion: {refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rtk_registration_is_part_of_the_input_key() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    fakes
        .context
        .set_upload(3, flown(survey_plan(HOME, -90.0, "k001", 1), 1));
    let a = hold_survey(&gcs, 1, 3, HOME, 6, T0).await;
    let rtk = Arc::new(AtomicBool::new(false));
    let registry = rtk.clone();
    let judging = start_judging_with(&gcs, &fakes, move |parts| {
        parts.rtk_registered = Arc::new(move |_: Sysid| registry.load(Ordering::SeqCst));
    })
    .await;

    let without = judging.judged(&a).await;
    assert!(!fakes.engine.last_for(&a).rtk_registered);
    rtk.store(true, Ordering::SeqCst);
    let with = judging.judged(&a).await;
    assert_eq!(
        fakes.engine.calls(),
        2,
        "RTK marked in the registry is a new input"
    );
    assert_ne!(with["input_key"], without["input_key"]);
    assert!(fakes.engine.last_for(&a).rtk_registered);
    assert_eq!(judging.judged(&a).await["input_key"], with["input_key"]);
    assert_eq!(fakes.engine.calls(), 2, "and that answer is stored");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_formation_retrieved_together_has_its_group_prefetched() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let mut judging = start_judging(&gcs, &fakes).await;
    let east = moved(HOME, 0.0, 80.0);
    fakes
        .context
        .set_upload(3, flown(survey_plan(HOME, -90.0, "k001", 1), 1));
    fakes
        .context
        .set_upload(4, flown(survey_plan(east, -90.0, "k002", 1), 2));
    let a = hold_survey(&gcs, 1, 3, HOME, 6, T0 + 1000).await;
    let b = hold_survey(&gcs, 2, 4, east, 6, T0 + 2000).await;
    (judging.service.waker())();

    let frame = tokio::time::timeout(HANG_GUARD, judging.ready_for(&[&a, &b]))
        .await
        .expect("the sorties that flew together are judged as a group");
    assert_eq!(frame.state, ReadyState::Judged);
    let calls = fakes.engine.calls();
    let (status, group) = judging.group(&[&b, &a]).await;
    assert_eq!(status, StatusCode::OK, "{group}");
    assert_eq!(group["state"], "judged", "{group}");
    assert_eq!(group["input_key"], json!(frame.input_key));
    assert_eq!(
        fakes.engine.calls(),
        calls,
        "the group request is answered from the prefetched row"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_guard_is_asked_before_each_concurrent_group() {
    let gcs = gcs().await;
    let fakes = Fakes::default();
    let judging = start_judging(&gcs, &fakes).await;
    let half = (DISARMED - ARMED_AT) / 2;
    for (sysid, upload) in [(3, 1), (4, 2), (5, 3)] {
        let plan = survey_plan(HOME, -90.0, &format!("k{upload:03}"), 1);
        fakes.context.set_upload(sysid, flown(plan, upload));
    }
    // a overlaps b and b overlaps c, but a ends as c arms: groups {a,b}, {a,b,c} and {b,c}.
    let a = hold_at(&gcs, 1, 3, ARMED_AT).await;
    let b = hold_at(&gcs, 2, 4, ARMED_AT + half).await;
    let c = hold_at(&gcs, 3, 5, ARMED_AT + 2 * half).await;
    for alone in [&a, &b, &c] {
        judging.judged(alone).await;
    }
    assert_eq!(fakes.engine.calls(), 3);

    fakes.engine.hold();
    (judging.service.waker())();
    tokio::time::timeout(HANG_GUARD, fakes.engine.entered(4))
        .await
        .expect("the first concurrent group is prefetched");
    fakes.guard.block();
    let asked = fakes.guard.asks();
    fakes.engine.release();
    tokio::select! {
        () = fakes.guard.asked_beyond(asked) => {}
        () = fakes.engine.entered(5) => {}
    }
    assert_eq!(
        fakes.engine.calls(),
        4,
        "a vehicle armed during one group's judgment holds back the next group"
    );

    fakes.guard.clear();
    tokio::time::timeout(HANG_GUARD, fakes.engine.entered(6))
        .await
        .expect("the other groups are prefetched once the guard clears");
    for group in [vec![&a, &b], vec![&a, &b, &c], vec![&b, &c]] {
        let (status, answer) = judging.group(&group).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["state"], "judged", "{answer}");
    }
    assert_eq!(fakes.engine.calls(), 6, "each group was judged once");
}
