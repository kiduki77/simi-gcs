// CI probe for nextest retries. Never merged.

#[test]
fn fails_on_first_attempt_only() {
    let marker = std::env::temp_dir().join("simi-ci-probe-first-attempt");
    if !marker.exists() {
        std::fs::write(&marker, b"").unwrap();
        panic!("first attempt fails on purpose");
    }
}

#[test]
fn fails_every_attempt() {
    panic!("consistent failure on purpose");
}
