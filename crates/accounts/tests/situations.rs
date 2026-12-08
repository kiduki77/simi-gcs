use accounts::AuthError;
use simi_http::DomainError;

#[test]
fn auth_error_situations_are_accounts_rows_of_the_error_table() {
    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let accounts_rows: Vec<&str> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            (columns[3] == "accounts").then_some(columns[0])
        })
        .collect();
    for situation in AuthError::situations() {
        assert!(
            accounts_rows.contains(situation),
            "{situation} is not an accounts row of table.tsv"
        );
    }
}
