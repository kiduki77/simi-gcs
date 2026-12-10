use fleet_agent::FleetAgentError;
use fleet_agent::captures::CaptureError;
use fleet_agent::provisioning::ProvisioningError;
use simi_http::DomainError;

#[test]
fn fleet_agent_error_situations_are_fleet_rows_of_the_error_table() {
    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let fleet_rows: Vec<&str> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            (columns[3] == "fleet").then_some(columns[0])
        })
        .collect();
    for situation in FleetAgentError::situations()
        .iter()
        .chain(CaptureError::situations())
        .chain(ProvisioningError::situations())
    {
        assert!(
            fleet_rows.contains(situation),
            "{situation} is not a fleet row of table.tsv"
        );
    }
}
