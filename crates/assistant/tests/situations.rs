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
            // The survey assistant's routes moved from the fleet survey router here (spec MIS-14).
            let survey_assistant = columns[4].starts_with("backend/api/routers/fleet_survey.py:");
            (columns[3] == "assistant" || survey_assistant).then_some(columns[0])
        })
        .collect();
    for situation in AssistantError::situations() {
        assert!(
            assistant_rows.contains(situation),
            "{situation} is not an assistant row of table.tsv"
        );
    }
}

#[test]
fn assistant_error_situations_hold_the_transcription_rows() {
    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let transcription: Vec<&str> = table
        .lines()
        .skip(1)
        .filter_map(|line| line.split('\t').next())
        .filter(|situation| situation.starts_with("assistant_post_transcription_"))
        .collect();
    assert_eq!(transcription.len(), 6, "{transcription:?}");
    for situation in transcription {
        assert!(
            AssistantError::situations().contains(&situation),
            "{situation} is covered by AssistantError"
        );
    }
}
