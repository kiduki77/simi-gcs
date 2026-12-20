use super::*;

fn item(seq: u32, command: u32, param1: f64) -> UploadedItem {
    UploadedItem {
        seq,
        frame: 3,
        command,
        current: 0,
        autocontinue: 1,
        param1: Some(param1),
        param2: Some(0.0),
        param3: Some(0.0),
        param4: None,
        x: 375_000_000 + seq as i32,
        y: 1_274_400_000,
        z: Some(50.0),
    }
}

/// `commands` in order from seq 0; a waypoint is 16, the trigger on 206 with a distance.
fn mission(commands: &[(u32, f64)]) -> Vec<UploadedItem> {
    commands
        .iter()
        .enumerate()
        .map(|(seq, (command, param1))| item(seq as u32, *command, *param1))
        .collect()
}

const WP: (u32, f64) = (16, 0.0);
const ON: (u32, f64) = (206, 20.0);
const OFF: (u32, f64) = (206, 0.0);
const TAKEOFF: (u32, f64) = (22, 0.0);
const RTL: (u32, f64) = (20, 0.0);

fn lines(survey: &Survey) -> Vec<(u16, u16)> {
    survey
        .lines
        .iter()
        .map(|line| (line.start, line.end))
        .collect()
}

#[test]
fn a_trigger_after_the_first_point_takes_that_point_as_the_line_start() {
    let survey = Survey::of(&mission(&[TAKEOFF, WP, WP, ON, WP, WP, WP, OFF, RTL]));
    assert_eq!(lines(&survey), [(2, 4), (5, 6)]);
}

#[test]
fn a_trigger_before_the_first_point_leaves_the_transit_out() {
    let survey = Survey::of(&mission(&[TAKEOFF, WP, ON, WP, WP, WP, WP, OFF, RTL]));
    assert_eq!(lines(&survey), [(3, 4), (5, 6)]);
}

#[test]
fn an_odd_point_with_no_waypoint_before_the_trigger_is_dropped() {
    let survey = Survey::of(&mission(&[TAKEOFF, ON, WP, WP, WP, OFF, RTL]));
    assert_eq!(lines(&survey), [(2, 3)]);
}

#[test]
fn a_section_left_open_ends_with_the_mission() {
    let survey = Survey::of(&mission(&[TAKEOFF, ON, WP, WP]));
    assert_eq!(lines(&survey), [(2, 3)]);
}

#[test]
fn mid_line_rewinds_to_its_start_and_a_line_start_stays() {
    let survey = Survey::of(&mission(&[TAKEOFF, WP, WP, ON, WP, WP, WP, OFF, RTL]));
    assert_eq!(survey.rewind(3), 2, "the trigger item is inside line 1");
    assert_eq!(survey.rewind(4), 2);
    assert_eq!(survey.rewind(5), 5);
    assert_eq!(survey.rewind(6), 5);
    assert_eq!(survey.rewind(7), 7, "past the last line");
    assert_eq!(survey.rewind(1), 1, "transit");
}

#[test]
fn a_mission_without_capture_has_no_lines() {
    let wire = mission(&[TAKEOFF, WP, WP, RTL]);
    let plan = plan(&wire, 2, Some(7)).unwrap();
    assert_eq!(
        (
            plan.resume_item,
            plan.line,
            plan.lines_remaining,
            plan.total_lines
        ),
        (2, None, 0, 0)
    );
    assert_eq!(plan.verification, ResumeVerification::Match);
}

#[test]
fn nothing_left_after_the_last_waypoint() {
    let wire = mission(&[TAKEOFF, WP, RTL]);
    assert_eq!(plan(&wire, 2, None), Err(ResumeError::NothingLeft));
    assert_eq!(plan(&wire, 3, None), Err(ResumeError::NothingLeft));
    assert_eq!(plan(&[], 1, None), Err(ResumeError::NothingLeft));
}

#[test]
fn ground_distance_matches_the_degree_length() {
    let from = PlanPoint {
        lat_deg: 37.5,
        lon_deg: 127.44,
    };
    let to = PlanPoint {
        lat_deg: 37.5 + 10.0 / METRES_PER_DEGREE,
        ..from
    };
    assert!((ground_distance_m(from, to) - 10.0).abs() < 1e-6);
}

#[test]
fn a_step_failure_carries_its_step_and_what_went_before() {
    let mut params = Params::new();
    params.insert("result".to_owned(), json!("denied"));
    let error = ResumeError::Step(ResumeStepFailure {
        step: ResumeStep::Arm,
        sent: vec![ResumeStep::SetCurrent],
        code: "vehicle_rejected",
        status: StatusCode::CONFLICT,
        params,
    });
    assert_eq!(error.code(), "vehicle_rejected");
    assert_eq!(
        Value::Object(error.params()),
        json!({ "result": "denied", "step": "arm", "sent": ["set_current"] })
    );
}

#[test]
fn resume_situations_are_mission_rows_of_the_error_table() {
    let table = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/error_semantics/table.tsv"
    ))
    .unwrap();
    let rows: Vec<&str> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            (columns[3] == "mission").then_some(columns[0])
        })
        .collect();
    for situation in ResumeError::situations() {
        assert!(rows.contains(situation), "{situation} is not a mission row");
    }
    assert_eq!(ResumeError::situations().len(), 14);
}
