//! How an imported sortie's capture records lay over the channel placement (#241, design 241's
//! implementer-owned rows): a record with no time keeps the channel time, and the first record of
//! a shutter wins over a later one.

mod support;

use ops_records::archive_io::FlownPlanAnswer;
use ops_records::index::{Holding, SortieKey};
use ops_records::judgment::material::Shutter;
use serde_json::Value;
use support::captures::mapping_camera;
use support::judgment::*;
use support::{Gcs, Options, gcs_with};

const HOME: (f64, f64) = (37.5, 127.0);

/// A six-shutter survey sortie held by a source GCS and imported into a second.
async fn imported() -> (Gcs, SortieKey) {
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
    let gcs = gcs_with(Options {
        filler: false,
        ..Options::default()
    })
    .await;
    import_into(&source, &gcs, &[&key]).await;
    (gcs, key)
}

async fn records(gcs: &Gcs, key: &SortieKey) -> Vec<Value> {
    stored_captures(gcs, key)
        .await
        .expect("the archive carried capture records")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn photo_1(records: &[Value]) -> Value {
    records
        .iter()
        .find(|record| record["image"]["name"] == "photos/00001.jpg")
        .cloned()
        .expect("a record of photo 1")
}

async fn judged_shutters(gcs: &Gcs, key: &SortieKey) -> Vec<Shutter> {
    let fakes = Fakes::default();
    start_judging(gcs, &fakes).await.judged(key).await;
    let wanted = sortie_ref(key);
    fakes
        .engine
        .last_for(key)
        .sorties()
        .find(|flight| flight.sortie == wanted)
        .expect("the judged sortie")
        .material
        .shutters()
        .to_vec()
}

fn shutter(shutters: &[Shutter], seq: i64) -> &Shutter {
    shutters
        .iter()
        .find(|shutter| shutter.seq == Some(seq))
        .unwrap_or_else(|| panic!("shutter {seq} in {shutters:?}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_without_a_time_keeps_the_channel_time() {
    let (gcs, key) = imported().await;
    let record = photo_1(&records(&gcs, &key).await);
    let utc_ns = record["time"]["utc_ns"]
        .as_i64()
        .unwrap_or_else(|| panic!("setup: photo 1 is timed: {record}"));
    edit_stored_records(&gcs, &key, |_, record| {
        if record["image"]["name"] == "photos/00001.jpg" {
            record["time"] = Value::Null;
        }
    })
    .await;

    let shutters = judged_shutters(&gcs, &key).await;
    assert_eq!(shutters.len(), 6, "{shutters:?}");
    let first = shutter(&shutters, 1);
    assert_eq!(first.at_us, utc_ns.div_euclid(1000), "the channel time");
    assert!(
        first.pose.is_some() && first.gnss.is_some(),
        "the record's pose and the channel GNSS stay: {first:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_record_of_a_shutter_wins() {
    let (gcs, key) = imported().await;
    let records = records(&gcs, &key).await;
    let first = photo_1(&records);
    let lat = first["position"]["lat_deg"]
        .as_f64()
        .unwrap_or_else(|| panic!("setup: photo 1 is placed: {first}"));
    let mut later = first.clone();
    later["position"]["lat_deg"] = Value::from(lat + 0.001);
    let mut text: String = records
        .iter()
        .chain([&later])
        .map(|record| format!("{record}\n"))
        .collect();
    text.push('\n');
    set_stored_captures(&gcs, &key, &text).await;

    let shutters = judged_shutters(&gcs, &key).await;
    let pose = shutter(&shutters, 1)
        .pose
        .expect("photo 1 keeps its record's pose");
    assert_eq!(pose.lat, lat, "the first record of shutter 1");
}
