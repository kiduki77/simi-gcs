//! A linked design's parameters beside the vehicle's, and design parameter proposals over HTTP
//! (spec FLT-36): a proposal is written only to a vehicle linked to its design, on its firmware,
//! never its safety or absent rows, and only the rows an administrator picked.

mod setup_support;

use axum::http::StatusCode;
use fleet_setup::DesignUnavailable;
use serde_json::{Value, json};
use setup_support::*;
use simi_mavlink::{Firmware, ParamValue};

fn assert_refused(status: StatusCode, body: &Value, want: StatusCode, code: &str) {
    assert_eq!(status, want, "{body}");
    assert_eq!(body["code"], code, "{body}");
}

fn row<'a>(view: &'a Value, name: &str) -> &'a Value {
    view["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("rows in {view}"))
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("{name} in {view}"))
}

fn plan_digest(preview: &Value) -> Value {
    let digest = preview["plan"]["plan_digest"].clone();
    assert!(digest.is_string(), "{preview}");
    digest
}

/// An ArduPilot 4.5 copter linked to the `x500-survey` design.
async fn linked_copter() -> Server {
    let gcs = Server::new(&ap_copter()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    gcs.link_design(Ok(Some((
        design_ref(DESIGN_HASH),
        design_baseline(&[("WPNAV_SPEED", 800.0)], &[]),
    ))));
    gcs
}

async fn preview_selected(gcs: &Server, proposed: &Value, selected: &[&str]) -> Value {
    let (status, preview) = gcs.proposal_preview(proposed, Some(selected)).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    preview
}

#[tokio::test]
async fn proposal_apply_refused_while_armed() {
    let gcs = Server::new(&ap_copter()).await;
    let shape = Shape::ready(Firmware::ArduPilot);
    gcs.ready(&shape, AP_45).await;
    gcs.link_design(Ok(Some((
        design_ref(DESIGN_HASH),
        design_baseline(&[("WPNAV_SPEED", 800.0)], &[]),
    ))));
    let proposed = proposal(
        DESIGN_HASH,
        "ardupilot",
        &[("WPNAV_SPEED", 800.0), ("PILOT_SPEED_UP", 300.0)],
    );
    let selected = ["WPNAV_SPEED", "PILOT_SPEED_UP"];
    let digest = plan_digest(&preview_selected(&gcs, &proposed, &selected).await);

    let blocked = shape.blocked();
    for (blocked, reason) in &blocked {
        gcs.put(blocked);
        let (status, body) = gcs.proposal_apply(&proposed, &selected, &digest).await;
        assert_refused(status, &body, StatusCode::CONFLICT, "vehicle_armed");
        assert_eq!(body["params"]["reason"], *reason, "{body}");
    }
    assert!(gcs.writes().is_empty(), "nothing reached the vehicle");
    let audits = gcs.audits("fleet.params.proposal_apply").await;
    assert_eq!(audits.len(), blocked.len(), "{audits:?}");
    for audit in &audits {
        assert_eq!(audit["sysid"], S1, "{audit}");
        assert_eq!(audit["outcome"], "stopped", "{audit}");
        assert_eq!(audit["rows"][0]["outcome"], "failed", "{audit}");
        assert_eq!(audit["rows"][0]["error"], "vehicle_armed", "{audit}");
        let (status, reverted) = gcs.revert(&audit["batch_id"]).await;
        assert_eq!(status, StatusCode::OK, "{reverted}");
        assert_eq!(reverted["rows"], json!([]), "{reverted}");
    }
    assert!(gcs.writes().is_empty());

    gcs.put(&shape);
    let (status, body) = gcs
        .proposal_apply_as(OPERATOR, &proposed, &selected, &digest)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(gcs.writes().is_empty());

    let (status, body) = gcs.proposal_apply(&proposed, &selected, &digest).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["batch"]["state"], "applied", "{body}");
    assert_eq!(gcs.writes(), ["PILOT_SPEED_UP=300", "WPNAV_SPEED=800"]);
}

#[tokio::test]
async fn a_proposal_for_another_design_is_refused() {
    let gcs = linked_copter().await;

    let foreign = proposal(OTHER_HASH, "ardupilot", &[("WPNAV_SPEED", 800.0)]);
    let (status, view) = gcs.proposal_preview(&foreign, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["design_match"], "other", "{view}");
    assert_eq!(row(&view, "WPNAV_SPEED")["selectable"], false, "{view}");

    let proposed = proposal(DESIGN_HASH, "ardupilot", &[("WPNAV_SPEED", 800.0)]);
    let preview = preview_selected(&gcs, &proposed, &["WPNAV_SPEED"]).await;
    assert_eq!(preview["design_match"], "linked", "{preview}");
    let digest = plan_digest(&preview);

    gcs.link_design(Ok(Some((
        design_ref(OTHER_HASH),
        design_baseline(&[("WPNAV_SPEED", 800.0)], &[]),
    ))));
    let (status, body) = gcs
        .proposal_apply(&proposed, &["WPNAV_SPEED"], &digest)
        .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "proposal_design_mismatch",
    );

    gcs.link_design(Ok(None));
    let (status, view) = gcs.proposal_preview(&proposed, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["design_match"], "none", "{view}");
    assert_eq!(row(&view, "WPNAV_SPEED")["selectable"], false, "{view}");
    let (status, body) = gcs
        .proposal_apply(&proposed, &["WPNAV_SPEED"], &digest)
        .await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "proposal_design_mismatch",
    );

    gcs.link_design(Err(DesignUnavailable));
    let (status, body) = gcs
        .proposal_apply(&proposed, &["WPNAV_SPEED"], &digest)
        .await;
    assert_refused(
        status,
        &body,
        StatusCode::SERVICE_UNAVAILABLE,
        "design_unavailable",
    );

    assert!(gcs.writes().is_empty());
}

#[tokio::test]
async fn a_proposal_for_another_firmware_is_refused() {
    let gcs = linked_copter().await;
    let items = [("WPNAV_SPEED", 800.0)];
    let digest = plan_digest(
        &preview_selected(
            &gcs,
            &proposal(DESIGN_HASH, "ardupilot", &items),
            &["WPNAV_SPEED"],
        )
        .await,
    );

    let px4 = proposal(DESIGN_HASH, "px4", &items);
    let (status, view) = gcs.proposal_preview(&px4, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["firmware_match"], false, "{view}");

    let (status, body) = gcs.proposal_apply(&px4, &["WPNAV_SPEED"], &digest).await;
    assert_refused(
        status,
        &body,
        StatusCode::CONFLICT,
        "proposal_firmware_mismatch",
    );
    assert_eq!(body["params"]["vehicle"], "ardupilot", "{body}");
    assert_eq!(body["params"]["proposal"], "px4", "{body}");
    assert!(gcs.writes().is_empty());
}

#[tokio::test]
async fn safety_and_missing_rows_are_never_written() {
    let gcs = linked_copter().await;
    let proposed = proposal(
        DESIGN_HASH,
        "ardupilot",
        &[
            ("WPNAV_SPEED", 800.0),
            ("RTL_ALT", 3000.0),
            ("FENCE_ACTION", 2.0),
            ("SCR_ENABLE", 1.0),
        ],
    );
    let (status, view) = gcs.proposal_preview(&proposed, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(row(&view, "WPNAV_SPEED")["selectable"], true, "{view}");
    let mut safety_reason = Value::Null;
    for name in ["RTL_ALT", "FENCE_ACTION"] {
        let safety = row(&view, name);
        assert_eq!(safety["safety"], true, "{safety}");
        assert_eq!(safety["selectable"], false, "{safety}");
        assert!(safety["blocked_by"].is_string(), "{safety}");
        safety_reason = safety["blocked_by"].clone();
    }
    let absent = row(&view, "SCR_ENABLE");
    assert_eq!(absent["selectable"], false, "{absent}");
    assert!(absent.get("current").is_none_or(Value::is_null), "{absent}");
    assert!(absent["blocked_by"].is_string(), "{absent}");
    assert_ne!(
        absent["blocked_by"], safety_reason,
        "an absent row and a safety row are blocked for different reasons"
    );

    let digest = plan_digest(&preview_selected(&gcs, &proposed, &["WPNAV_SPEED"]).await);
    for (name, reason) in [
        ("RTL_ALT", &safety_reason),
        ("FENCE_ACTION", &safety_reason),
        ("SCR_ENABLE", &absent["blocked_by"]),
    ] {
        let (status, body) = gcs
            .proposal_apply(&proposed, &["WPNAV_SPEED", name], &digest)
            .await;
        assert_refused(
            status,
            &body,
            StatusCode::UNPROCESSABLE_ENTITY,
            "proposal_row_not_selectable",
        );
        assert_eq!(body["params"]["name"], name, "{body}");
        assert_eq!(&body["params"]["reason"], reason, "{body}");
    }
    let (status, body) = gcs
        .proposal_apply(&proposed, &["WPNAV_SPEED", "PILOT_SPEED_UP"], &digest)
        .await;
    assert_refused(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "proposal_row_unknown",
    );
    assert_eq!(body["params"]["name"], "PILOT_SPEED_UP", "{body}");
    assert!(gcs.writes().is_empty());
}

#[tokio::test]
async fn only_selected_rows_are_written() {
    let gcs = linked_copter().await;
    let proposed = proposal(
        DESIGN_HASH,
        "ardupilot",
        &[
            ("WPNAV_SPEED", 800.0),
            ("PILOT_SPEED_UP", 300.0),
            ("LAND_SPEED", 70.0),
            ("WPNAV_SPEED_UP", 250.0),
        ],
    );
    let selected = ["LAND_SPEED", "WPNAV_SPEED", "WPNAV_SPEED_UP"];
    let preview = preview_selected(&gcs, &proposed, &selected).await;
    assert_eq!(
        names(&preview["plan"]["rows"]),
        ["LAND_SPEED", "WPNAV_SPEED"],
        "an unselected row and a row already at its value are not planned: {preview}"
    );

    let (status, body) = gcs
        .proposal_apply(&proposed, &selected, &plan_digest(&preview))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["batch"]["state"], "applied", "{body}");
    assert_eq!(outcomes(&body["batch"]["rows"]), ["written", "written"]);
    assert_eq!(body["batch"]["rows"][0]["outcome"]["read"], 70, "{body}");
    assert_eq!(body["batch"]["rows"][1]["outcome"]["read"], 800.0, "{body}");
    assert_eq!(gcs.writes(), ["LAND_SPEED=70", "WPNAV_SPEED=800"]);
    assert_eq!(gcs.held("PILOT_SPEED_UP"), ParamValue::Int(250));
}

#[tokio::test]
async fn compare_shows_design_beside_vehicle() {
    let gcs = Server::new(&ap_copter()).await;
    gcs.ready(&Shape::ready(Firmware::ArduPilot), AP_45).await;
    let list = gcs.list().await;

    let (status, view) = gcs.compare().await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], "no_design", "{view}");

    gcs.link_design(Ok(Some((
        design_ref(DESIGN_HASH),
        design_baseline(
            &[
                ("WPNAV_SPEED", 1000.0),
                ("PILOT_SPEED_UP", 300.0),
                ("RTL_ALT", 3000.0),
                ("SCR_ENABLE", 1.0),
            ],
            &[("MPC_XY_CRUISE", 8.0)],
        ),
    ))));
    let (status, view) = gcs.compare().await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], "compared", "{view}");
    assert_eq!(view["design"]["id"], "x500-survey", "{view}");
    assert_eq!(view["design"]["content_hash"], DESIGN_HASH, "{view}");
    assert_eq!(view["firmware"], "ardupilot", "{view}");
    assert_eq!(view["list_revision"], list["revision"], "{view}");
    assert_eq!(
        names(&view["rows"]).len(),
        4,
        "only the vehicle firmware's values: {view}"
    );

    let same = row(&view, "WPNAV_SPEED");
    assert_eq!(same["state"], "same", "{same}");
    assert_eq!(same["design_value"], 1000.0, "{same}");
    assert_eq!(same["current"], 1000.0, "{same}");
    let differs = row(&view, "PILOT_SPEED_UP");
    assert_eq!(differs["state"], "differs", "{differs}");
    assert_eq!(differs["design_value"], 300.0, "{differs}");
    assert_eq!(differs["current"], 250.0, "{differs}");
    assert_eq!(differs["safety"], false, "{differs}");
    assert_eq!(differs["selectable"], true, "{differs}");
    let safety = row(&view, "RTL_ALT");
    assert_eq!(safety["state"], "differs", "{safety}");
    assert_eq!(safety["safety"], true, "{safety}");
    assert_eq!(safety["selectable"], false, "{safety}");
    let missing = row(&view, "SCR_ENABLE");
    assert_eq!(missing["state"], "missing_on_vehicle", "{missing}");
    assert!(
        missing.get("current").is_none_or(Value::is_null),
        "{missing}"
    );
    assert_eq!(missing["selectable"], false, "{missing}");

    gcs.link_design(Ok(Some((
        design_ref(DESIGN_HASH),
        design_baseline(&[], &[("MPC_XY_CRUISE", 8.0)]),
    ))));
    let (status, view) = gcs.compare().await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["state"], "no_values", "{view}");
    assert_eq!(view["design"]["id"], "x500-survey", "{view}");

    gcs.link_design(Err(DesignUnavailable));
    let (status, view) = gcs.compare().await;
    assert_refused(
        status,
        &view,
        StatusCode::SERVICE_UNAVAILABLE,
        "design_unavailable",
    );
}

#[tokio::test]
async fn invalid_proposals_are_refused() {
    let gcs = linked_copter().await;
    let mut wrong_format = proposal(DESIGN_HASH, "ardupilot", &[("WPNAV_SPEED", 800.0)]);
    wrong_format["format"] = json!("simi-vehicle-design");
    let duplicate = proposal(
        DESIGN_HASH,
        "ardupilot",
        &[("WPNAV_SPEED", 800.0), ("WPNAV_SPEED", 900.0)],
    );

    let (status, body) = gcs.proposal_preview(&wrong_format, None).await;
    assert_refused(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "proposal_invalid",
    );
    assert!(body["params"]["problem"].is_string(), "{body}");

    let (status, body) = gcs
        .proposal_apply(&duplicate, &["WPNAV_SPEED"], &json!("0".repeat(64)))
        .await;
    assert_refused(
        status,
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "proposal_invalid",
    );
    assert!(body["params"]["problem"].is_string(), "{body}");
    assert!(gcs.writes().is_empty());
}
