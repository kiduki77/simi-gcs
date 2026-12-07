use simi_http::{DomainError, HttpError};

#[test]
fn http_error_situations_are_rows_of_the_error_table() {
    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let ids: Vec<&str> = table
        .lines()
        .skip(1)
        .map(|line| line.split('\t').next().unwrap())
        .collect();
    for situation in HttpError::situations() {
        assert!(ids.contains(situation), "{situation} is not in table.tsv");
    }
}
