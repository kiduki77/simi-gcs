//! The sortie list, calendar and single sortie view at `/api/ops/v1/sorties` (spec REC-01, REC-02,
//! REC-04, REC-05; design G6-04 rows L1-L7, C1-C2, W1-W3).

mod sortie_query;

use std::collections::BTreeMap;

use axum::http::StatusCode;
use ops_records::RecordOrigin;
use ops_records::cache::Fill;
use ops_records::index;
use serde_json::{Value, json};
use sortie_query::{
    DEV_A, DEV_B, DEV_C, Gcs, encode, fix, item_keys, key, key_text, local_ms, round7, sortie,
    utc_ms,
};

/// One page: its keys, `total`, and `next_cursor`.
async fn page(gcs: &Gcs, query: &str, limit: u32, cursor: Option<&str>) -> (Vec<String>, Value) {
    let mut uri = format!("/sorties?{query}&limit={limit}");
    if let Some(cursor) = cursor {
        uri.push_str(&format!("&cursor={}", encode(cursor)));
    }
    let body = gcs.ok(&uri).await;
    assert_eq!(body["storage"], "ok", "{uri}: {body}");
    (item_keys(&body), body)
}

/// Follows `next_cursor` from `cursor` until it is null and returns every key in order. Every page
/// must report `total`.
async fn walk(gcs: &Gcs, query: &str, limit: u32, cursor: Option<String>) -> Vec<String> {
    let mut keys = Vec::new();
    let mut cursor = cursor;
    for _ in 0..200 {
        let (found, body) = page(gcs, query, limit, cursor.as_deref()).await;
        assert!(body["total"].is_u64(), "every page has a total: {body}");
        keys.extend(found);
        match &body["next_cursor"] {
            Value::Null => return keys,
            Value::String(next) => cursor = Some(next.clone()),
            other => panic!("next_cursor is a string or null, not {other}"),
        }
    }
    panic!("paging {query} with limit {limit} never ended");
}

fn keys(list: &[(&str, &str)]) -> Vec<String> {
    list.iter()
        .map(|(device, sortie)| key_text(device, sortie))
        .collect()
}

fn count(found: &[String], key: &str) -> usize {
    found.iter().filter(|found| found.as_str() == key).count()
}

fn item<'a>(page: &'a Value, device: &str, sortie: &str) -> &'a Value {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["device_id"] == device && item["sortie_id"] == sortie)
        .unwrap_or_else(|| panic!("{device}/{sortie} is listed: {page}"))
}

const KST: i64 = 540;
const DEC_8: (i64, i64, i64) = (2026, 12, 8);

#[tokio::test]
async fn list_filters_order_and_total() {
    let gcs = Gcs::new().await;
    let kst = |hour, minute| local_ms(KST, DEC_8, hour, minute);
    gcs.put([
        sortie(DEV_A, "a-ten").flown(kst(10, 0), 754_600),
        sortie(DEV_A, "a-noon-sim")
            .sysid(Some(2))
            .origin(RecordOrigin::Sim)
            .armed(kst(12, 0))
            .disarmed(kst(12, 0) - 1000),
        sortie(DEV_A, "a-noon").armed(kst(12, 0)),
        sortie(DEV_B, "b-noon").armed(kst(12, 0)),
        sortie(DEV_B, "b-next-midnight").armed(local_ms(KST, (2026, 12, 9), 0, 0)),
        sortie(DEV_A, "a-before").armed(kst(0, 0) - 1),
        sortie(DEV_C, "c-midnight").armed(kst(0, 0)),
        sortie(DEV_A, "a-undated"),
        sortie(DEV_C, "c-nine-s3").sysid(Some(3)).armed(kst(9, 0)),
    ])
    .await;

    let everything = gcs.ok("/sorties?limit=500").await;
    assert_eq!(
        item_keys(&everything),
        keys(&[
            (DEV_B, "b-next-midnight"),
            (DEV_A, "a-noon"),
            (DEV_A, "a-noon-sim"),
            (DEV_B, "b-noon"),
            (DEV_A, "a-ten"),
            (DEV_C, "c-nine-s3"),
            (DEV_C, "c-midnight"),
            (DEV_A, "a-before"),
            (DEV_A, "a-undated"),
        ]),
        "newest armed first, ties by device then sortie id, undated last"
    );
    assert_eq!(everything["total"], 9);
    assert_eq!(everything["next_cursor"], Value::Null);

    let ten = item(&everything, DEV_A, "a-ten");
    assert_eq!(ten["sysid"], 1);
    assert_eq!(ten["origin"], "real");
    assert_eq!(ten["generation"], 1);
    assert_eq!(ten["armed_at_ms"], kst(10, 0));
    assert_eq!(ten["disarmed_at_ms"], kst(10, 0) + 754_600);
    assert_eq!(ten["flight_s"], 755, "754.6 s rounds to 755");
    assert_eq!(ten["end_reason"], "disarm");
    assert_eq!(ten["holding"], "all");
    assert_eq!(ten["archive_state"], "ok");
    assert_eq!(
        item(&everything, DEV_A, "a-noon-sim")["flight_s"],
        Value::Null,
        "a disarm stamped before the arm gives no flight time"
    );
    assert_eq!(item(&everything, DEV_A, "a-noon")["flight_s"], Value::Null);
    let undated = item(&everything, DEV_A, "a-undated");
    assert_eq!(undated["armed_at_ms"], Value::Null);
    assert_eq!(undated["flight_s"], Value::Null);

    let day = "from=2026-12-08&to=2026-12-08&tz_offset_minutes=540";
    let filtered = gcs
        .ok(&format!("/sorties?{day}&sysid=1&origin=real&limit=500"))
        .await;
    assert_eq!(
        item_keys(&filtered),
        keys(&[
            (DEV_A, "a-noon"),
            (DEV_B, "b-noon"),
            (DEV_A, "a-ten"),
            (DEV_C, "c-midnight"),
        ]),
        "local midnight starts the day, the next local midnight is outside it"
    );
    assert_eq!(filtered["total"], 4);

    let (first, body) = page(&gcs, &format!("{day}&sysid=1&origin=real"), 2, None).await;
    assert_eq!(first, keys(&[(DEV_A, "a-noon"), (DEV_B, "b-noon")]));
    assert_eq!(body["total"], 4, "total counts every match, not the page");
    assert!(body["next_cursor"].is_string());
    assert_eq!(
        walk(&gcs, &format!("{day}&sysid=1&origin=real"), 2, None).await,
        item_keys(&filtered),
        "the pages together are the whole list"
    );

    let two_vehicles = gcs.ok(&format!("/sorties?{day}&sysid=1,2&limit=500")).await;
    assert_eq!(
        item_keys(&two_vehicles),
        keys(&[
            (DEV_A, "a-noon"),
            (DEV_A, "a-noon-sim"),
            (DEV_B, "b-noon"),
            (DEV_A, "a-ten"),
            (DEV_C, "c-midnight"),
        ])
    );
    assert_eq!(two_vehicles["total"], 5);

    let sim = gcs
        .ok(&format!("/sorties?{day}&origin=sim&limit=500"))
        .await;
    assert_eq!(item_keys(&sim), keys(&[(DEV_A, "a-noon-sim")]));
    assert_eq!(sim["total"], 1);
}

#[tokio::test]
async fn query_cursor_stable() {
    let gcs = Gcs::new().await;
    let t0 = utc_ms(2026, 12, 1, 0, 0, 0);
    let minute = 60_000;
    let mut held = Vec::new();
    for i in 0..10 {
        let at = if i == 6 {
            t0 + 5 * minute
        } else {
            t0 + i * minute
        };
        held.push(sortie(DEV_A, &format!("r{i:02}")).armed(at));
    }
    held.push(sortie(DEV_B, "r05").armed(t0 + 5 * minute));
    held.push(sortie(DEV_A, "u-1"));
    held.push(sortie(DEV_A, "u-2"));
    held.push(sortie(DEV_B, "u-3"));
    let original: Vec<String> = held.iter().map(sortie_query::Held::key).collect();
    gcs.put(held).await;

    let query = "tz_offset_minutes=0";
    let (first, body) = page(&gcs, query, 4, None).await;
    assert_eq!(
        first,
        keys(&[
            (DEV_A, "r09"),
            (DEV_A, "r08"),
            (DEV_A, "r07"),
            (DEV_A, "r05"),
        ]),
        "the page ends inside a run of equal arm times"
    );
    assert_eq!(body["total"], 14);
    let cursor = body["next_cursor"].as_str().unwrap().to_owned();

    gcs.put([
        sortie(DEV_C, "new-newest").armed(t0 + 100 * minute),
        sortie(DEV_C, "new-oldest").armed(t0 - 100 * minute),
        sortie(DEV_C, "new-undated"),
        sortie(DEV_A, "r03").generation(2).armed(t0 + 3 * minute),
        sortie(DEV_A, "r08").generation(2).armed(t0 + 8 * minute),
    ])
    .await;
    let rest = walk(&gcs, query, 4, Some(cursor)).await;
    let seen: Vec<String> = first.iter().chain(&rest).cloned().collect();

    for key in &original {
        assert_eq!(
            count(&seen, key),
            1,
            "{key} was held throughout and is listed exactly once: {seen:?}"
        );
    }
    for key in [
        key_text(DEV_C, "new-newest"),
        key_text(DEV_C, "new-oldest"),
        key_text(DEV_C, "new-undated"),
    ] {
        assert!(count(&seen, &key) <= 1, "{key} at most once: {seen:?}");
    }
    assert_eq!(
        rest[..2],
        keys(&[(DEV_A, "r06"), (DEV_B, "r05")]),
        "the next page resumes inside the run of equal arm times"
    );

    let (_, again) = page(&gcs, query, 500, None).await;
    assert_eq!(
        item(&again, DEV_A, "r03")["generation"],
        2,
        "the re-indexed row is read at its new generation"
    );
}

#[tokio::test]
async fn undated_sorties_list_last_and_never_match_a_range() {
    let gcs = Gcs::new().await;
    let t0 = utc_ms(2026, 12, 1, 6, 0, 0);
    gcs.put([
        sortie(DEV_B, "d-1").armed(t0 + 3000),
        sortie(DEV_A, "d-2").armed(t0 + 2000),
        sortie(DEV_C, "d-3").armed(t0 + 1000),
        sortie(DEV_B, "u-a"),
        sortie(DEV_A, "u-c"),
        sortie(DEV_A, "u-b"),
    ])
    .await;
    let all = keys(&[
        (DEV_B, "d-1"),
        (DEV_A, "d-2"),
        (DEV_C, "d-3"),
        (DEV_A, "u-b"),
        (DEV_A, "u-c"),
        (DEV_B, "u-a"),
    ]);

    let query = "tz_offset_minutes=0";
    let (first, body) = page(&gcs, query, 3, None).await;
    assert_eq!(first, all[..3], "a page of only dated sorties");
    assert_eq!(body["total"], 6);
    for limit in 1..=4 {
        assert_eq!(
            walk(&gcs, query, limit, None).await,
            all,
            "with limit {limit} the cursor crosses from dated into undated sorties"
        );
    }

    for range in [
        "from=2000-01-01&to=2099-12-31&tz_offset_minutes=0",
        "from=2026-12-01&to=2026-12-01&tz_offset_minutes=0",
    ] {
        let dated = gcs.ok(&format!("/sorties?{range}&limit=500")).await;
        assert_eq!(item_keys(&dated), all[..3], "{range}: no undated sortie");
        assert_eq!(dated["total"], 3, "{range}");
    }
}

#[tokio::test]
async fn an_unreadable_index_is_unavailable_not_empty() {
    let unavailable = json!({"storage": "unavailable"});
    let reads = |key: String| {
        [
            "/sorties".to_owned(),
            "/sorties?from=2026-12-01&to=2026-12-31&tz_offset_minutes=540".to_owned(),
            "/sorties/calendar?month=2026-12&tz_offset_minutes=540".to_owned(),
            format!("/sorties/tracks?keys={}", encode(&key)),
        ]
    };

    let corrupt = Gcs::new().await;
    let held = sortie(DEV_A, "s-1").flown(utc_ms(2026, 12, 3, 1, 0, 0), 60_000);
    let key = held.key();
    corrupt.put([held]).await;
    corrupt
        .index_sql("UPDATE sorties SET armed_at_ms = 'noon', generation = 'two'")
        .await;
    for uri in reads(key.clone()) {
        assert_eq!(
            corrupt.ok(&uri).await,
            unavailable,
            "{uri}: a row this build does not read makes the answer unavailable"
        );
    }

    let closed = Gcs::new().await;
    closed.put([sortie(DEV_A, "s-1")]).await;
    closed.close_index().await;
    for uri in reads(key) {
        assert_eq!(
            closed.ok(&uri).await,
            unavailable,
            "{uri}: an index that cannot be read is unavailable, never empty"
        );
    }
}

#[tokio::test]
async fn origin_filter_separates_sim_sorties() {
    let gcs = Gcs::new().await;
    let at = local_ms(KST, DEC_8, 10, 0);
    gcs.put([
        sortie(DEV_A, "real-1").armed(at),
        sortie(DEV_A, "sim-1").origin(RecordOrigin::Sim).armed(at),
        sortie(DEV_B, "real-2"),
        sortie(DEV_B, "sim-2").origin(RecordOrigin::Sim),
    ])
    .await;

    for (origin, expected) in [
        ("sim", keys(&[(DEV_A, "sim-1"), (DEV_B, "sim-2")])),
        ("real", keys(&[(DEV_A, "real-1"), (DEV_B, "real-2")])),
    ] {
        let page = gcs.ok(&format!("/sorties?origin={origin}&limit=500")).await;
        assert_eq!(item_keys(&page), expected, "origin={origin}");
        assert_eq!(page["total"], 2);
        for item in page["items"].as_array().unwrap() {
            assert_eq!(item["origin"], origin, "{item}");
        }
    }

    let all = gcs.ok("/sorties?limit=500").await;
    assert_eq!(all["total"], 4);
    for item in all["items"].as_array().unwrap() {
        let expected = if item["sortie_id"].as_str().unwrap().starts_with("sim") {
            "sim"
        } else {
            "real"
        };
        assert_eq!(item["origin"], expected, "every item carries its origin");
    }

    let calendar = gcs
        .ok("/sorties/calendar?month=2026-12&tz_offset_minutes=540&origin=sim")
        .await;
    assert_eq!(
        calendar["days"],
        json!([{"day": "2026-12-08", "count": 1, "flight_s": 0}])
    );
    assert_eq!(calendar["undated"], 1);
}

#[tokio::test]
async fn origin_never_changes_after_first_index() {
    let gcs = Gcs::new().await;
    let at = utc_ms(2026, 12, 2, 3, 0, 0);
    gcs.put([
        sortie(DEV_A, "first-sim")
            .origin(RecordOrigin::Sim)
            .armed(at),
        sortie(DEV_A, "first-real").armed(at),
    ])
    .await;
    gcs.put([
        sortie(DEV_A, "first-sim")
            .generation(2)
            .armed(at + 1000)
            .origin(RecordOrigin::Real),
        sortie(DEV_A, "first-real")
            .generation(2)
            .armed(at + 1000)
            .origin(RecordOrigin::Sim),
    ])
    .await;

    for (id, origin) in [
        ("first-sim", RecordOrigin::Sim),
        ("first-real", RecordOrigin::Real),
    ] {
        let target = key(DEV_A, id);
        let stored = gcs
            .store
            .read(move |conn| index::get(conn, &target))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.row.origin, origin, "{id} keeps its first origin");
        assert_eq!(
            stored.row.generation.get(),
            2,
            "the rest of the row moved on"
        );
        assert_eq!(stored.row.armed_at_ms, Some(at + 1000));
    }

    let page = gcs.ok("/sorties?limit=500").await;
    assert_eq!(item(&page, DEV_A, "first-sim")["origin"], "sim");
    assert_eq!(item(&page, DEV_A, "first-real")["origin"], "real");
    let sims = gcs.ok("/sorties?origin=sim&limit=500").await;
    assert_eq!(item_keys(&sims), keys(&[(DEV_A, "first-sim")]));
}

#[tokio::test]
async fn a_moved_sort_key_never_breaks_paging() {
    let gcs = Gcs::new().await;
    let t0 = utc_ms(2026, 12, 4, 0, 0, 0);
    let minute = 60_000;
    let mut held: Vec<_> = (0..6)
        .map(|i| sortie(DEV_A, &format!("m{i}")).armed(t0 + i * minute))
        .collect();
    held.push(sortie(DEV_A, "mu"));
    gcs.put(held).await;

    let query = "tz_offset_minutes=0";
    let (first, body) = page(&gcs, query, 2, None).await;
    assert_eq!(first, keys(&[(DEV_A, "m5"), (DEV_A, "m4")]));
    let cursor = body["next_cursor"].as_str().unwrap().to_owned();
    gcs.put([
        sortie(DEV_A, "m5").generation(2).armed(t0 - 10 * minute),
        sortie(DEV_A, "mu")
            .generation(2)
            .armed(t0 + 2 * minute + 30_000),
        sortie(DEV_A, "m1").generation(2).armed(t0 + 100 * minute),
    ])
    .await;
    let seen: Vec<String> = first
        .iter()
        .cloned()
        .chain(walk(&gcs, query, 2, Some(cursor)).await)
        .collect();
    for unmoved in ["m4", "m3", "m2", "m0"] {
        assert_eq!(
            count(&seen, &key_text(DEV_A, unmoved)),
            1,
            "{unmoved} exactly once: {seen:?}"
        );
    }
    for moved in ["m5", "mu", "m1"] {
        assert!(
            count(&seen, &key_text(DEV_A, moved)) <= 2,
            "{moved} at most twice: {seen:?}"
        );
    }

    let gcs = Gcs::new().await;
    gcs.put([
        sortie(DEV_A, "n0").armed(t0),
        sortie(DEV_A, "n1").armed(t0 + minute),
        sortie(DEV_A, "nu1"),
        sortie(DEV_A, "nu2"),
        sortie(DEV_A, "nu3"),
    ])
    .await;
    let mut seen = Vec::new();
    let mut cursor = None;
    for _ in 0..3 {
        let (found, body) = page(&gcs, query, 1, cursor.as_deref()).await;
        seen.extend(found);
        cursor = body["next_cursor"].as_str().map(str::to_owned);
    }
    assert_eq!(
        seen,
        keys(&[(DEV_A, "n1"), (DEV_A, "n0"), (DEV_A, "nu1")]),
        "the cursor now points into the undated sorties"
    );
    gcs.put([
        sortie(DEV_A, "n0").generation(2),
        sortie(DEV_A, "nu3").generation(2).armed(t0 + 2 * minute),
    ])
    .await;
    seen.extend(walk(&gcs, query, 1, cursor).await);
    for unmoved in ["n1", "nu1", "nu2"] {
        assert_eq!(
            count(&seen, &key_text(DEV_A, unmoved)),
            1,
            "{unmoved} exactly once: {seen:?}"
        );
    }
    for moved in ["n0", "nu3"] {
        assert!(
            count(&seen, &key_text(DEV_A, moved)) <= 2,
            "{moved} at most twice: {seen:?}"
        );
    }
}

/// `day -> (count, flight_s)` of a calendar answer.
fn days(calendar: &Value) -> BTreeMap<String, (u64, u64)> {
    calendar["days"]
        .as_array()
        .unwrap_or_else(|| panic!("a calendar with days: {calendar}"))
        .iter()
        .map(|day| {
            (
                day["day"].as_str().unwrap().to_owned(),
                (
                    day["count"].as_u64().unwrap(),
                    day["flight_s"].as_u64().unwrap(),
                ),
            )
        })
        .collect()
}

#[tokio::test]
async fn calendar_counts_by_local_start_day() {
    let gcs = Gcs::new().await;
    let kst = |ymd, hour, minute| local_ms(KST, ymd, hour, minute);
    gcs.put([
        sortie(DEV_A, "d1").flown(kst((2026, 12, 1), 0, 30), 1_000_600),
        sortie(DEV_A, "d2").flown(kst((2026, 12, 1), 23, 50), 1_800_600),
        sortie(DEV_A, "d3").armed(kst((2026, 12, 15), 10, 0)),
        sortie(DEV_A, "d4")
            .armed(kst((2026, 12, 15), 11, 0))
            .disarmed(kst((2026, 12, 15), 11, 0) - 5000),
        sortie(DEV_A, "d5").flown(kst((2026, 12, 15), 12, 0), 500_300),
        sortie(DEV_A, "d6").flown(kst((2026, 12, 31), 23, 59), 30_000),
        sortie(DEV_A, "d7").flown(kst((2027, 1, 1), 0, 0), 30_000),
        sortie(DEV_A, "d8").flown(kst((2026, 11, 30), 23, 59), 30_000),
        sortie(DEV_B, "d9")
            .sysid(Some(7))
            .flown(kst((2026, 12, 20), 8, 0), 60_000),
        sortie(DEV_A, "u1"),
        sortie(DEV_B, "u2").sysid(Some(7)),
    ])
    .await;

    let calendar = gcs
        .ok("/sorties/calendar?month=2026-12&tz_offset_minutes=540")
        .await;
    assert_eq!(calendar["storage"], "ok");
    assert_eq!(calendar["month"], "2026-12");
    assert_eq!(
        days(&calendar),
        BTreeMap::from([
            ("2026-12-01".to_owned(), (2, 2801)),
            ("2026-12-15".to_owned(), (3, 500)),
            ("2026-12-20".to_owned(), (1, 60)),
            ("2026-12-31".to_owned(), (1, 30)),
        ]),
        "a sortie counts on its local start day; flight seconds round the day's summed ms"
    );
    assert_eq!(calendar["undated"], 2);

    let one_vehicle = gcs
        .ok("/sorties/calendar?month=2026-12&tz_offset_minutes=540&sysid=1")
        .await;
    assert_eq!(
        days(&one_vehicle),
        BTreeMap::from([
            ("2026-12-01".to_owned(), (2, 2801)),
            ("2026-12-15".to_owned(), (3, 500)),
            ("2026-12-31".to_owned(), (1, 30)),
        ])
    );
    assert_eq!(one_vehicle["undated"], 1);
}

#[tokio::test]
async fn calendar_and_list_agree_on_day_boundaries() {
    let gcs = Gcs::new().await;
    let offsets: [(i64, u8, &str); 4] = [
        (-720, 1, "m720"),
        (0, 2, "0"),
        (540, 3, "540"),
        (840, 4, "840"),
    ];
    let mut held = Vec::new();
    for (offset, sysid, name) in offsets {
        held.push(
            sortie(DEV_A, &format!("mid-{name}"))
                .sysid(Some(sysid))
                .flown(local_ms(offset, (2026, 12, 10), 0, 0), 600_000),
        );
        held.push(
            sortie(DEV_A, &format!("cross-{name}"))
                .sysid(Some(sysid))
                .armed(local_ms(offset, (2026, 12, 9), 23, 30))
                .disarmed(local_ms(offset, (2026, 12, 10), 0, 30)),
        );
    }
    gcs.put(held).await;

    for (offset, sysid, _) in offsets {
        for filter in [String::new(), format!("&sysid={sysid}")] {
            let calendar = days(
                &gcs.ok(&format!(
                    "/sorties/calendar?month=2026-12&tz_offset_minutes={offset}{filter}"
                ))
                .await,
            );
            for day in ["2026-12-09", "2026-12-10", "2026-12-11"] {
                let list = gcs
                    .ok(&format!(
                        "/sorties?from={day}&to={day}&tz_offset_minutes={offset}{filter}&limit=500"
                    ))
                    .await;
                let counted = calendar.get(day).map_or(0, |(count, _)| *count);
                assert_eq!(
                    counted,
                    list["total"].as_u64().unwrap(),
                    "offset {offset}{filter}, {day}: calendar and list agree"
                );
            }
        }
        let own = days(
            &gcs.ok(&format!(
                "/sorties/calendar?month=2026-12&tz_offset_minutes={offset}&sysid={sysid}"
            ))
            .await,
        );
        assert_eq!(
            own.get("2026-12-10").map(|(count, _)| *count),
            Some(1),
            "offset {offset}: armed at local midnight starts that day"
        );
        assert_eq!(
            own.get("2026-12-09").map(|(count, _)| *count),
            Some(1),
            "offset {offset}: crossing midnight counts on the start day"
        );
        assert_eq!(own.get("2026-12-11"), None, "offset {offset}");
    }
}

/// A position file of two fixes along longitude 127, from `south` to `north`.
fn north_south(south: f64, north: f64) -> String {
    format!(
        "{}\n{}\n",
        fix(round7(south), 127.0, 10.0),
        fix(round7(north), 127.0, 10.0)
    )
}

const METERS_PER_DEGREE_LAT: f64 = 111_320.0;

fn reach_of(view: &Value) -> Vec<(String, String)> {
    view["with"]
        .as_array()
        .unwrap_or_else(|| panic!("a view with `with`: {view}"))
        .iter()
        .map(|entry| {
            let reach = match entry["state"].as_str().unwrap() {
                "held" => {
                    assert_eq!(
                        entry["sortie"]["sortie_id"],
                        entry["key"].as_str().unwrap().split('/').nth(1).unwrap()
                    );
                    entry["reach"].as_str().unwrap().to_owned()
                }
                state => state.to_owned(),
            };
            (entry["key"].as_str().unwrap().to_owned(), reach)
        })
        .collect()
}

#[tokio::test]
async fn with_keeps_the_500m_chain_from_the_primary() {
    let gcs = Gcs::new().await;
    let gap = |meters: f64| meters / METERS_PER_DEGREE_LAT;
    let b_south = 37.001 + gap(400.0);
    let c_south = 37.001 + gap(900.0);
    let d_north = 37.0 - gap(2000.0);
    let tracks = [
        ("p", north_south(37.0, 37.001)),
        ("a", north_south(37.0005, 37.0015)),
        ("b", north_south(b_south, b_south + 0.001)),
        ("c", north_south(c_south, c_south + 0.001)),
        ("d", north_south(d_north - 0.001, d_north)),
        ("n", "{\"t\":1,\"fc_boot_ns\":1,\"v\":{\"lat\":null,\"lon\":null,\"alt_amsl_m\":40,\"alt_rel_m\":10}}\n".to_owned()),
        ("p2", String::new()),
        ("x", north_south(38.0, 38.001)),
        ("y", north_south(38.001 + gap(3000.0), 38.002 + gap(3000.0))),
        ("z", north_south(38.0002, 38.0008)),
    ];
    let mut held = Vec::new();
    for (id, text) in &tracks {
        let file = gcs.position(DEV_A, id, 1, text);
        held.push(sortie(DEV_A, id).file(file));
    }
    held.push(sortie(DEV_A, "h"));
    gcs.put(held).await;
    assert!(matches!(gcs.fill().await, Fill::Done { failed: 0, .. }));
    let late = gcs.position(DEV_A, "r", 1, &north_south(37.0, 37.001));
    gcs.put([sortie(DEV_A, "r").file(late)]).await;

    let with: Vec<String> = ["c", "a", "b", "d", "n", "h", "r", "m"]
        .iter()
        .map(|id| key_text(DEV_A, id))
        .collect();
    let view = gcs
        .ok(&format!(
            "/sorties/{DEV_A}/p?with={}",
            encode(&with.join(","))
        ))
        .await;
    assert_eq!(view["sortie"]["device_id"], DEV_A);
    assert_eq!(view["sortie"]["sortie_id"], "p");
    let expected: Vec<(String, String)> = [
        ("c", "chosen"),
        ("a", "chosen"),
        ("b", "chosen"),
        ("d", "too_far"),
        ("n", "no_position"),
        ("h", "no_position"),
        ("r", "not_ready"),
        ("m", "missing"),
    ]
    .iter()
    .map(|(id, reach)| (key_text(DEV_A, id), (*reach).to_owned()))
    .collect();
    assert_eq!(
        reach_of(&view),
        expected,
        "c is 900 m from the primary but 389 m from b, so the chain keeps it"
    );

    let with: Vec<String> = ["n", "x", "y", "z"]
        .iter()
        .map(|id| key_text(DEV_A, id))
        .collect();
    let unplaced = gcs
        .ok(&format!(
            "/sorties/{DEV_A}/p2?with={}",
            encode(&with.join(","))
        ))
        .await;
    let expected: Vec<(String, String)> = [
        ("n", "no_position"),
        ("x", "chosen"),
        ("y", "too_far"),
        ("z", "chosen"),
    ]
    .iter()
    .map(|(id, reach)| (key_text(DEV_A, id), (*reach).to_owned()))
    .collect();
    assert_eq!(
        reach_of(&unplaced),
        expected,
        "a primary without a position: the chain starts at the first placed entry"
    );
}

#[tokio::test]
async fn the_sortie_view_refuses_what_it_cannot_answer() {
    let gcs = Gcs::new().await;
    gcs.put([sortie(DEV_A, "p")]).await;
    let primary = key_text(DEV_A, "p");

    for uri in [
        format!("/sorties/{DEV_A}/unheld"),
        format!("/sorties/{DEV_A}/bad.id"),
        "/sorties/not%20a%20device/p".to_owned(),
    ] {
        let (status, body) = gcs.get(&uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["code"], "sortie_not_held", "{uri}");
    }

    let variant = "dx-000000000000000a";
    let mut eleven: Vec<String> = vec![primary.clone()];
    eleven.extend((1..=11).map(|i| key_text(DEV_A, &format!("w-{i:02}"))));
    eleven.push(primary.clone());
    eleven.push(key_text(DEV_A, "w-01"));
    eleven.push(key_text(variant, "w-02"));
    let (status, body) = gcs
        .get(&format!(
            "/sorties/{DEV_A}/p?with={}",
            encode(&eleven.join(","))
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = body["with"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        11,
        "the primary and repeats are dropped, not counted: {body}"
    );
    assert!(entries.iter().all(|entry| entry["state"] == "missing"));

    let mut twelve = eleven.clone();
    twelve.push(key_text(variant, "w-12"));
    let (status, body) = gcs
        .get(&format!(
            "/sorties/{DEV_A}/p?with={}",
            encode(&twelve.join(","))
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "sortie_keys_too_many");
    assert_eq!(body["params"], json!({"limit": 11, "count": 12}));

    gcs.close_index().await;
    let (status, body) = gcs.get(&format!("/sorties/{DEV_A}/p")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "records_unavailable");
}

#[tokio::test]
async fn the_sortie_view_with_an_unreadable_cache_is_503() {
    let gcs = Gcs::new().await;
    let p = gcs.position(DEV_A, "p", 1, &north_south(37.0, 37.001));
    let q = gcs.position(DEV_A, "q", 1, &north_south(37.0005, 37.0015));
    gcs.put([sortie(DEV_A, "p").file(p), sortie(DEV_A, "q").file(q)])
        .await;
    assert_eq!(
        gcs.fill().await,
        Fill::Done {
            derived: 2,
            failed: 0
        }
    );
    let uri = format!("/sorties/{DEV_A}/p?with={}", encode(&key_text(DEV_A, "q")));
    let before = gcs.ok(&uri).await;
    assert_eq!(before["with"][0]["reach"], "chosen");

    gcs.close_cache().await;
    let (status, body) = gcs.get(&uri).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "never every entry not_ready: {body}"
    );
    assert_eq!(body["code"], "records_unavailable");
}
