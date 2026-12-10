use ops_video::auth_hook::MediaAuthRefused;
use simi_http::DomainError;

#[test]
fn media_auth_situations_are_ops_rows_of_the_error_table() {
    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let ops_rows: Vec<&str> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            (columns[3] == "ops").then_some(columns[0])
        })
        .collect();
    for situation in MediaAuthRefused::situations() {
        assert!(
            ops_rows.contains(situation),
            "{situation} is not an ops row of table.tsv"
        );
    }
}
