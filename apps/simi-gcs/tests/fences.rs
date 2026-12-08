//! The fence API on the real binary: written fences persist, bad ones are refused, every change
//! is audited.

mod common;

use common::{call, eventually, first_admin, json, login, start};
use serde_json::{Value, json};

fn square(lon: f64, lat: f64, side: f64) -> Value {
    json!({
        "type": "Polygon",
        "coordinates": [[
            [lon, lat], [lon + side, lat], [lon + side, lat + side], [lon, lat + side], [lon, lat]
        ]]
    })
}

fn registry(server: &common::Server, cookie: &str) -> Value {
    let reply = call(server, "GET", "/api/ops/v1/fences", Some(cookie), "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    json(&reply)
}

#[test]
fn fences_persist_refuse_bad_shapes_and_are_audited() {
    let root = tempfile::tempdir().unwrap();
    {
        let server = start(root.path());
        let cookie = first_admin(&server, root.path());
        eventually("the registry is read", || {
            registry(&server, &cookie)["state"] == "loaded"
        });
        assert_eq!(registry(&server, &cookie)["fences"], json!([]));

        let field = json!({ "kind": "keep_in", "polygon": square(127.0, 37.5, 0.01) });
        assert_eq!(
            call(
                &server,
                "PUT",
                "/api/ops/v1/fences/field",
                None,
                &field.to_string()
            )
            .status,
            401
        );
        let put = call(
            &server,
            "PUT",
            "/api/ops/v1/fences/field",
            Some(&cookie),
            &field.to_string(),
        );
        assert_eq!(put.status, 200, "{}", put.body);
        let put = json(&put);
        assert_eq!(put["revision"], 1);
        assert_eq!(put["kind"], "keep_in");
        assert_eq!(put["applies_to"], Value::Null);
        assert_eq!(put["updated_by"], "user:admin");

        let school = json!({
            "kind": "keep_out",
            "polygon": square(127.002, 37.502, 0.001),
            "applies_to": [3, 1],
        });
        let put = call(
            &server,
            "PUT",
            "/api/ops/v1/fences/school",
            Some(&cookie),
            &school.to_string(),
        );
        assert_eq!(put.status, 200, "{}", put.body);
        assert_eq!(json(&put)["applies_to"], json!([1, 3]));

        let again = call(
            &server,
            "PUT",
            "/api/ops/v1/fences/field",
            Some(&cookie),
            &field.to_string(),
        );
        assert_eq!(json(&again)["revision"], 2, "a rewrite bumps the revision");

        let bowtie = json!({
            "kind": "keep_out",
            "polygon": {
                "type": "Polygon",
                "coordinates": [[[127.0, 37.5], [127.01, 37.51], [127.01, 37.5], [127.0, 37.51], [127.0, 37.5]]]
            }
        });
        let refused = call(
            &server,
            "PUT",
            "/api/ops/v1/fences/bowtie",
            Some(&cookie),
            &bowtie.to_string(),
        );
        assert_eq!(refused.status, 422, "{}", refused.body);
        assert_eq!(json(&refused)["code"], "invalid_fence");
        assert!(json(&refused)["params"]["problem"].is_string());

        let nobody =
            json!({ "kind": "keep_out", "polygon": square(127.0, 37.5, 0.01), "applies_to": [] });
        let refused = call(
            &server,
            "PUT",
            "/api/ops/v1/fences/nobody",
            Some(&cookie),
            &nobody.to_string(),
        );
        assert_eq!(refused.status, 422, "{}", refused.body);

        let unknown = call(
            &server,
            "DELETE",
            "/api/ops/v1/fences/nothing",
            Some(&cookie),
            "",
        );
        assert_eq!(unknown.status, 404);
        assert_eq!(json(&unknown)["code"], "unknown_fence");

        let preview = call(
            &server,
            "POST",
            "/api/ops/v1/vehicles/9/clamp-preview",
            Some(&cookie),
            &json!({ "lat_deg": 37.5, "lon_deg": 127.0 }).to_string(),
        );
        assert_eq!(preview.status, 404, "no vehicle 9: {}", preview.body);
    }

    let server = start(root.path());
    let cookie = login(&server);
    eventually("the registry is read again", || {
        registry(&server, &cookie)["state"] == "loaded"
    });
    let fences = registry(&server, &cookie)["fences"].clone();
    let names: Vec<&str> = fences
        .as_array()
        .unwrap()
        .iter()
        .map(|fence| fence["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["field", "school"], "both fences survive a restart");
    assert_eq!(fences[0]["revision"], 2);

    let removed = call(
        &server,
        "DELETE",
        "/api/ops/v1/fences/school",
        Some(&cookie),
        "",
    );
    assert_eq!(removed.status, 204, "{}", removed.body);
    assert_eq!(
        registry(&server, &cookie)["fences"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    drop(server);

    let db = simi_store::rusqlite::Connection::open(root.path().join("var/gcs.db")).unwrap();
    let audited: Vec<(String, String)> = db
        .prepare("SELECT kind, target FROM audit_events WHERE kind LIKE 'ops.fence.%' ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let audited: Vec<(&str, &str)> = audited
        .iter()
        .map(|(kind, target)| (kind.as_str(), target.as_str()))
        .collect();
    assert_eq!(
        audited,
        [
            ("ops.fence.put", "/fences/field"),
            ("ops.fence.put", "/fences/school"),
            ("ops.fence.put", "/fences/field"),
            ("ops.fence.delete", "/fences/school"),
        ],
        "refused writes leave no row"
    );
}
