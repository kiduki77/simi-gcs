use std::path::Path;

use capture_quality::read_sparse;
use serde_json::Value;

#[test]
fn colmap_sparse_fixture_reads() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let model = read_sparse(&fixtures.join("colmap_sparse_min")).unwrap();
    let expected: Value = serde_json::from_slice(
        &std::fs::read(fixtures.join("colmap_sparse_min.expected.json")).unwrap(),
    )
    .unwrap();

    let cameras = expected["cameras"].as_array().unwrap();
    assert_eq!(model.cameras.len(), cameras.len());
    for (got, want) in model.cameras.iter().zip(cameras) {
        assert_eq!(u64::from(got.id), want["id"].as_u64().unwrap());
        let model_name = format!("{:?}", got.model).to_uppercase().replace('_', "");
        assert_eq!(model_name, want["model"].as_str().unwrap().replace('_', ""));
        assert_eq!(got.width, want["width"].as_u64().unwrap());
        assert_eq!(got.height, want["height"].as_u64().unwrap());
        let params: Vec<f64> = want["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        assert_eq!(got.params, params);
    }

    let images = expected["images"].as_array().unwrap();
    assert_eq!(
        model.images.len(),
        images.len(),
        "the unregistered fifth photo is absent"
    );
    for (got, want) in model.images.iter().zip(images) {
        assert_eq!(u64::from(got.id), want["id"].as_u64().unwrap());
        assert_eq!(got.name, want["name"].as_str().unwrap());
        assert_eq!(
            u64::from(got.camera_id),
            want["camera_id"].as_u64().unwrap()
        );
        assert_eq!(
            u64::from(got.observations),
            want["observations"].as_u64().unwrap()
        );
        for (c, w) in got.centre().iter().zip(want["centre"].as_array().unwrap()) {
            assert!((c - w.as_f64().unwrap()).abs() < 1e-9);
        }
    }

    let points = expected["points"].as_array().unwrap();
    assert_eq!(model.points.len(), points.len());
    for (got, want) in model.points.iter().zip(points) {
        assert_eq!(got.id, want["id"].as_u64().unwrap());
        let xyz: Vec<f64> = want["xyz"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        assert_eq!(got.xyz.to_vec(), xyz);
        assert_eq!(got.error_px, want["error"].as_f64().unwrap());
        let track: Vec<u64> = want["track"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e[0].as_u64().unwrap())
            .collect();
        assert_eq!(
            got.track.iter().map(|&i| u64::from(i)).collect::<Vec<_>>(),
            track
        );
    }
}

#[test]
fn truncated_or_oversized_files_are_refused() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/colmap_sparse_min");
    let cameras = std::fs::read(dir.join("cameras.bin")).unwrap();
    let images = std::fs::read(dir.join("images.bin")).unwrap();
    let points = std::fs::read(dir.join("points3D.bin")).unwrap();
    use capture_quality::colmap::parse_sparse;
    assert!(parse_sparse(&cameras, &images, &points).is_ok());
    assert!(parse_sparse(&cameras[..cameras.len() - 1], &images, &points).is_err());
    assert!(parse_sparse(&cameras, &images[..images.len() - 3], &points).is_err());
    let mut huge = points.clone();
    huge[..8].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(parse_sparse(&cameras, &images, &huge).is_err());
    let mut extra = points;
    extra.push(0);
    assert!(parse_sparse(&cameras, &images, &extra).is_err());
}
