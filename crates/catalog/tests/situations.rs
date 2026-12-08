use catalog::CatalogError;
use simi_http::DomainError;

#[test]
fn catalog_error_situations_are_catalog_rows_of_the_error_table() {
    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let catalog_rows: Vec<&str> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            (columns[3] == "catalog").then_some(columns[0])
        })
        .collect();
    for situation in CatalogError::situations() {
        assert!(
            catalog_rows.contains(situation),
            "{situation} is not a catalog row of table.tsv"
        );
    }
}
