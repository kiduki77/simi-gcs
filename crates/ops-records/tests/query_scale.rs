//! The sortie list over 10,000 held sorties: every page and `total` stay right, and the elapsed
//! time of a filtered first page is printed for the record (design G6-04 section 6). No time is
//! asserted.

mod sortie_query;

use std::time::Instant;

use sortie_query::{DEV_A, Gcs, item_keys, sortie, utc_ms};

#[tokio::test]
async fn ten_thousand_sorties_page_and_count() {
    let gcs = Gcs::new().await;
    let t0 = utc_ms(2026, 1, 1, 0, 0, 0);
    gcs.put((0..10_000_i64).map(|i| {
        let held = sortie(DEV_A, &format!("s-{i:05}")).sysid(Some(1 + (i % 4) as u8));
        if i % 10 == 0 {
            held
        } else {
            held.flown(t0 + i * 600_000, 300_000)
        }
    }))
    .await;

    let started = Instant::now();
    let page = gcs
        .ok("/sorties?from=2026-01-01&to=2026-12-31&tz_offset_minutes=540&sysid=2&limit=50")
        .await;
    println!(
        "query_scale: filtered first page of 10,000 sorties in {:?}",
        started.elapsed()
    );
    assert_eq!(
        page["total"], 2500,
        "every sysid 2 sortie is odd, so dated: {page}"
    );
    assert_eq!(item_keys(&page).len(), 50);

    let mut seen = 0;
    let mut cursor: Option<String> = None;
    loop {
        let uri = match &cursor {
            Some(cursor) => format!("/sorties?limit=500&cursor={cursor}"),
            None => "/sorties?limit=500".to_owned(),
        };
        let page = gcs.ok(&uri).await;
        assert_eq!(page["total"], 10_000);
        seen += item_keys(&page).len();
        match page["next_cursor"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(seen, 10_000, "the pages together hold every sortie once");
}
