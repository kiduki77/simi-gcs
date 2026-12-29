//! An imported sortie is judged the way its own log is (#241, G6-11 끝): the frozen rows E1, E2,
//! E4, E6 and E7 of design 241. A source GCS judges its own sortie and exports it; a second GCS
//! imports and judges it. Both read the same cameras, flown plan and terrain, so the bodies may
//! differ only by how the imported arm places shutters.

mod support;

use ops_records::archive_io::FlownPlanAnswer;
use ops_records::index::{Holding, SortieKey};
use ops_records::judgment::material::Shutter;
use serde_json::{Value, json};
use simi_store::Durability;
use simi_store::rusqlite::params;
use support::captures::{
    ARMED_FC, EPOCH_NS, Exif, MS, Pose, S, SortieDir, fc_stamp, mapping_camera,
};
use support::judgment::*;
use support::{Gcs, Options, gcs_with};

const HOME: (f64, f64) = (37.5, 127.0);
/// C11's float tolerance (`records_full.py`).
const FLOAT_TOLERANCE: f64 = 1e-6;

async fn importer() -> Gcs {
    gcs_with(Options {
        filler: false,
        ..Options::default()
    })
    .await
}

/// A GCS whose exports carry the mapping camera and the nadir plan over [`HOME`], the same ones
/// its own judgment reads through `fakes`.
async fn source(fakes: &Fakes) -> Gcs {
    let source = gcs_with(Options {
        filler: false,
        seed: support::SEED_B,
        ..Options::default()
    })
    .await;
    let plan = survey_plan(HOME, -90.0, "k001", 1);
    *source.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    *source.context.plan.lock().unwrap() = FlownPlanAnswer::Flown(plan.clone());
    fakes.context.set_cameras(3, Some(vec![mapping_camera()]));
    fakes.context.set_upload(3, flown(plan, 1));
    source
}

/// One sortie held by a source GCS and imported into a second, each with its own fakes.
struct Pair {
    source: Gcs,
    source_fakes: Fakes,
    importer: Gcs,
    importer_fakes: Fakes,
    key: SortieKey,
}

async fn pair(dir: &SortieDir, holding: Holding) -> Pair {
    let source_fakes = Fakes::default();
    let source = source(&source_fakes).await;
    let key = hold_sortie(&source, &sortie_id(1), 3, dir, holding, T0).await;
    let importer = importer().await;
    import_into(&source, &importer, &[&key]).await;
    Pair {
        source,
        source_fakes,
        importer,
        importer_fakes: Fakes::default(),
        key,
    }
}

impl Pair {
    /// The source's own judgment and the importer's, as `GET .../judgment` answers them.
    async fn judge_both(&self) -> (Value, Value) {
        let own = start_judging(&self.source, &self.source_fakes).await;
        let own = own.judged(&self.key).await;
        let imported = start_judging(&self.importer, &self.importer_fakes).await;
        let imported = imported.judged(&self.key).await;
        (own, imported)
    }

    /// The shutters each side's engine got, own first.
    fn shutters(&self) -> (Vec<Shutter>, Vec<Shutter>) {
        let of = |fakes: &Fakes| {
            let inputs = fakes.engine.last_for(&self.key);
            let wanted = sortie_ref(&self.key);
            inputs
                .sorties()
                .find(|flight| flight.sortie == wanted)
                .unwrap_or_else(|| panic!("{wanted:?} is a judged sortie"))
                .material
                .shutters()
                .to_vec()
        };
        (of(&self.source_fakes), of(&self.importer_fakes))
    }
}

/// Where two judgment bodies differ: floats beyond [`FLOAT_TOLERANCE`], anything else at all.
fn differences(expected: &Value, got: &Value, path: &str, found: &mut Vec<String>) {
    match (expected, got) {
        (Value::Object(e), Value::Object(g)) => {
            let only: Vec<&String> = e
                .keys()
                .filter(|key| !g.contains_key(*key))
                .chain(g.keys().filter(|key| !e.contains_key(*key)))
                .collect();
            if !only.is_empty() {
                found.push(format!("{path}: keys {only:?} on one side only"));
                return;
            }
            for (key, value) in e {
                differences(value, &g[key], &format!("{path}.{key}"), found);
            }
        }
        (Value::Array(e), Value::Array(g)) => {
            if e.len() != g.len() {
                found.push(format!("{path}: {} items, {} imported", e.len(), g.len()));
                return;
            }
            for (i, (e, g)) in e.iter().zip(g).enumerate() {
                differences(e, g, &format!("{path}[{i}]"), found);
            }
        }
        (Value::Number(e), Value::Number(g)) if e.is_f64() || g.is_f64() => {
            let (e, g) = (e.as_f64().unwrap(), g.as_f64().unwrap());
            if (e - g).abs() > FLOAT_TOLERANCE {
                found.push(format!("{path}: {e} then {g}"));
            }
        }
        _ => {
            if expected != got {
                found.push(format!("{path}: {expected} then {got}"));
            }
        }
    }
}

fn assert_same_judgment(own: &Value, imported: &Value) {
    assert!(own["judgment"].is_object(), "{own}");
    let mut found = Vec::new();
    differences(
        &own["judgment"],
        &imported["judgment"],
        "judgment",
        &mut found,
    );
    assert!(
        found.is_empty(),
        "the imported judgment equals its exporter's, but {} differ:\n{}",
        found.len(),
        found.join("\n")
    );
}

fn by_seq(shutters: &[Shutter], seq: i64) -> &Shutter {
    shutters
        .iter()
        .find(|s| s.seq == Some(seq))
        .unwrap_or_else(|| panic!("shutter seq {seq}: {shutters:?}"))
}

fn seqs(shutters: &[Shutter]) -> Vec<Option<i64>> {
    shutters.iter().map(|s| s.seq).collect()
}

/// One `gnss.0.quality` line per shutter, by its index.
fn mixed_quality(i: u32) -> Value {
    match i % 10 {
        7 => {
            json!({"fix_type": "static", "h_acc_m": 0.8, "v_acc_m": 1.4, "satellites": 5, "hdop": 3.5})
        }
        8 => {
            json!({"fix_type": "ppp", "h_acc_m": 0.3, "v_acc_m": 0.5, "satellites": 12, "hdop": 1.1})
        }
        9 => {
            json!({"fix_type": "no_fix", "h_acc_m": null, "v_acc_m": null, "satellites": 5, "hdop": 3.5})
        }
        _ => {
            json!({"fix_type": "rtk_fixed", "h_acc_m": 0.045, "v_acc_m": 0.055, "satellites": 20, "hdop": 0.6})
        }
    }
}

/// [`survey_dir`] over [`HOME`] with every photo held, armed 0.4 m above home, and GNSS quality
/// lines that mix fix words, 45 mm accuracies, 5 satellites and hdop 3.5.
fn mixed_gnss_dir(shutters: u32) -> SortieDir {
    let no_quality = |at: (f64, f64), alt_rel_m: f64| Pose {
        gnss: None,
        ..pose_at(at, alt_rel_m)
    };
    let mut dir = SortieDir::new(Some(EPOCH_NS), ARMED_FC, ARMED_FC + FLIGHT_S * S);
    dir.pose(ARMED_FC, &no_quality(HOME, 0.4));
    dir.sample("gnss.0.quality", ARMED_FC, mixed_quality(0));
    for i in 0..shutters {
        let fc = ARMED_FC + 60 * S + u64::from(i) * 250 * MS;
        let at = moved(HOME, f64::from(i % 20) * 5.0 - 50.0, 0.0);
        dir.bracket(fc, &no_quality(at, 50.0));
        dir.sample("gnss.0.quality", fc - 40 * MS, mixed_quality(i));
        dir.sample("gnss.0.quality", fc + 60 * MS, mixed_quality(i));
        let seq = i + 1;
        dir.shot(
            fc,
            seq,
            fc_stamp(fc, Some(MS)),
            &format!("photos/{seq:05}.jpg"),
            &Exif::exposure_only(),
        );
    }
    dir
}

/// E1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_imported_sortie_is_judged_as_its_own_log() {
    let pair = pair(&mixed_gnss_dir(20), Holding::All).await;
    let (own, imported) = pair.judge_both().await;
    assert_same_judgment(&own, &imported);
}

/// E2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imported_shutters_read_gnss_and_height_from_the_channels() {
    let pair = pair(&mixed_gnss_dir(20), Holding::All).await;
    pair.judge_both().await;
    let (own, imported) = pair.shutters();
    assert_eq!(own.len(), 20, "{own:?}");
    assert_eq!(seqs(&imported), seqs(&own), "the same shutters");
    for own in &own {
        let seq = own.seq.unwrap();
        let imported = by_seq(&imported, seq);
        assert!(
            own.gnss.is_some() && own.pose.is_some(),
            "setup: own {own:?}"
        );
        assert_eq!(
            imported.gnss, own.gnss,
            "shutter {seq}: the channel's GNSS sample, field by field"
        );
        assert_eq!(
            imported.pose.map(|p| p.alt_rel_m),
            own.pose.map(|p| p.alt_rel_m),
            "shutter {seq}: the channel's height above home"
        );
    }
}

/// E4.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_imported_shutter_without_a_channel_height_has_no_pose() {
    let mut dir = survey_dir(HOME, 6, 6);
    for (i, seq) in [7u32, 8].into_iter().enumerate() {
        let fc = ARMED_FC + 900 * S + i as u64 * 500 * MS;
        dir.shot(
            fc,
            seq,
            fc_stamp(fc, Some(MS)),
            &format!("photos/{seq:05}.jpg"),
            &Exif::exposure_only(),
        );
    }
    let source = gcs_with(Options {
        filler: false,
        seed: support::SEED_B,
        ..Options::default()
    })
    .await;
    *source.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    *source.context.plan.lock().unwrap() = FlownPlanAnswer::NoPlan;
    let key = hold_sortie(&source, &sortie_id(1), 3, &dir, Holding::All, T0).await;
    let gcs = importer().await;
    import_into(&source, &gcs, &[&key]).await;

    let text = stored_captures(&gcs, &key)
        .await
        .expect("the archive carried capture records");
    let first = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|record| record["image"]["name"] == "photos/00001.jpg")
        .expect("a record of photo 1");
    assert!(
        first["position"].is_object() && first["attitude"].is_object(),
        "setup: photo 1 is bracketed: {first}"
    );
    edit_stored_records(&gcs, &key, |_, record| {
        let name = record["image"]["name"].as_str().unwrap_or_default();
        if name == "photos/00007.jpg" || name == "photos/00008.jpg" {
            record["position"] = first["position"].clone();
            record["attitude"] = first["attitude"].clone();
        }
    })
    .await;

    let fakes = Fakes::default();
    let judging = start_judging(&gcs, &fakes).await;
    judging.judged(&key).await;
    let inputs = fakes.engine.last_for(&key);
    let wanted = sortie_ref(&key);
    let shutters = inputs
        .sorties()
        .find(|flight| flight.sortie == wanted)
        .expect("the judged sortie")
        .material
        .shutters()
        .to_vec();
    assert_eq!(shutters.len(), 8, "{shutters:?}");
    for seq in [7, 8] {
        let shutter = by_seq(&shutters, seq);
        assert!(
            shutter.pose.is_none(),
            "no channel height at the gap, so no pose, whatever the record holds: {shutter:?}"
        );
    }
    for seq in 1..=6 {
        assert!(
            by_seq(&shutters, seq).pose.is_some(),
            "a bracketed shutter keeps its pose: {shutters:?}"
        );
    }
}

/// E6.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_less_shutters_are_placed_from_the_channels() {
    let pair = pair(&survey_dir(HOME, 10, 6), Holding::Some).await;
    let records = stored_captures(&pair.importer, &pair.key)
        .await
        .expect("the archive carried capture records");
    assert_eq!(
        records
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        6,
        "setup: records for the held photos only"
    );
    let (own, imported) = pair.judge_both().await;
    assert_same_judgment(&own, &imported);

    let (own, imported) = pair.shutters();
    assert_eq!(seqs(&imported), seqs(&own), "the same shutters");
    for seq in 7..=10 {
        let (own, imported) = (by_seq(&own, seq), by_seq(&imported, seq));
        assert!(
            own.pose.is_some() && own.gnss.is_some(),
            "setup: own {own:?}"
        );
        assert_eq!(imported.pose, own.pose, "shutter {seq}: the channel pose");
        assert_eq!(imported.gnss, own.gnss, "shutter {seq}: the channel GNSS");
    }
}

/// The importer's kept `captures` cleared, as when the export's join failed.
async fn forget_stored_captures(gcs: &Gcs, key: &SortieKey) {
    let (device, sortie) = (
        key.device.as_str().to_owned(),
        key.sortie.as_str().to_owned(),
    );
    gcs.store
        .write(Durability::Normal, move |tx| {
            let changed = tx.execute(
                "UPDATE sortie_context SET captures = NULL WHERE device_id = ?1 AND sortie_id = ?2",
                params![device, sortie],
            )?;
            assert_eq!(changed, 1, "the sortie was imported");
            Ok::<_, simi_store::StoreError>(())
        })
        .await
        .unwrap();
}

/// E7.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_without_captures_is_placed_from_the_channels() {
    let pair = pair(&survey_dir(HOME, 6, 6), Holding::All).await;
    forget_stored_captures(&pair.importer, &pair.key).await;
    assert_eq!(stored_captures(&pair.importer, &pair.key).await, None);
    pair.judge_both().await;

    let (own, imported) = pair.shutters();
    assert_eq!(own.len(), 6, "{own:?}");
    assert_eq!(seqs(&imported), seqs(&own), "the same shutters");
    for own in &own {
        let seq = own.seq.unwrap();
        let imported = by_seq(&imported, seq);
        assert!(own.pose.is_some(), "setup: own {own:?}");
        assert_eq!(imported.at_us, own.at_us, "shutter {seq}: the channel time");
        assert_eq!(imported.pose, own.pose, "shutter {seq}: the channel pose");
        assert_eq!(imported.gnss, own.gnss, "shutter {seq}: the channel GNSS");
    }
}
