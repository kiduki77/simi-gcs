use assistant::AssistantError;
use simi_http::DomainError;

#[test]
fn assistant_error_situations_are_assistant_rows_of_the_error_table() {
    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let assistant_rows: Vec<&str> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            (columns[3] == "assistant").then_some(columns[0])
        })
        .collect();
    for situation in AssistantError::situations() {
        assert!(
            assistant_rows.contains(situation),
            "{situation} is not an assistant row of table.tsv"
        );
    }
}
