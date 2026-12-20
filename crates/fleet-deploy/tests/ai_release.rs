//! The release a vehicle downloads, derived from a `.dxmodel` (G5-26).

mod ai_support;

use std::path::Path;

use ai_support::{dxmodel, sha256_hex};
use fleet_deploy::kinds::ai_model::{DeriveError, DerivedRelease, derive_release};
use simi_wire::release::{FileDigest, ModelBundle};

const ONNX: &[u8] = b"onnx weights of the detector";

/// Writes the package under `dir` and answers its path and sha256.
fn package(dir: &Path) -> (std::path::PathBuf, String) {
    let bytes = dxmodel(ONNX, None, None);
    let path = dir.join("detector.dxmodel");
    std::fs::write(&path, &bytes).unwrap();
    (path, sha256_hex(&bytes))
}

fn entry(package: &Path, name: &str) -> Vec<u8> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(package).unwrap()).unwrap();
    let mut entry = archive.by_name(name).unwrap();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
    bytes
}

fn same_release(a: &DerivedRelease, b: &DerivedRelease) {
    assert_eq!(a.release_digest, b.release_digest);
    assert_eq!(a.release_sha256, b.release_sha256);
    assert_eq!(a.release_size, b.release_size);
    assert_eq!(a.blob_sha256, b.blob_sha256);
    assert_eq!(a.blob_size, b.blob_size);
}

#[test]
fn derived_release_matches_wire() {
    let dir = tempfile::tempdir().unwrap();
    let (package, model) = package(dir.path());
    let releases = dir.path().join("deploy-releases");

    let derived = derive_release(&releases, &model, &package).unwrap();
    let home = releases.join(&model);
    assert_eq!(derived.blob_path, home.join("model.onnx"));
    assert_eq!(
        derived.release_path,
        home.join(format!("{}.dxrelease", derived.release_digest))
    );
    assert_eq!(std::fs::read(&derived.blob_path).unwrap(), ONNX);
    assert_eq!(derived.blob_sha256, sha256_hex(ONNX));
    assert_eq!(derived.blob_size, ONNX.len() as u64);

    let bytes = std::fs::read(&derived.release_path).unwrap();
    assert_eq!(derived.release_sha256, sha256_hex(&bytes));
    assert_eq!(derived.release_size, bytes.len() as u64);
    let bundle = ModelBundle::read(&bytes).expect("the drone's installer reads the bundle");
    assert!(
        !bundle.entries().contains_key("model.onnx"),
        "the blob travels apart"
    );
    assert_eq!(
        bundle.signature(),
        Some(entry(&package, "signature.json").as_slice()),
        "signature.json is carried"
    );
    for name in ["manifest.json", "labels.txt", "test/sample.jpg"] {
        assert_eq!(bundle.entries()[name], entry(&package, name), "{name}");
    }
    let document = bundle
        .release_document(FileDigest::of(ONNX))
        .expect("a release document");
    assert_eq!(
        derived.release_digest,
        document.digest().unwrap().to_string(),
        "the digest the drone recomputes from the bundle and the blob"
    );

    let again = derive_release(&releases, &model, &package).unwrap();
    same_release(&derived, &again);

    std::fs::remove_dir_all(&releases).unwrap();
    let rebuilt = derive_release(&releases, &model, &package).unwrap();
    same_release(&derived, &rebuilt);
    assert_eq!(
        std::fs::read(&rebuilt.release_path).unwrap(),
        bytes,
        "the same package gives the same bundle bytes"
    );

    let elsewhere = dir.path().join("other-releases");
    let copy = derive_release(&elsewhere, &model, &package).unwrap();
    assert_eq!(std::fs::read(&copy.release_path).unwrap(), bytes);
}

#[test]
fn derive_race_reuses_verified_target() {
    let dir = tempfile::tempdir().unwrap();
    let (package, model) = package(dir.path());
    let reference = derive_release(&dir.path().join("reference"), &model, &package).unwrap();
    let bundle = std::fs::read(&reference.release_path).unwrap();
    let release_name = format!("{}.dxrelease", reference.release_digest);

    // Another derivation already wrote both files, and a download holds them open.
    let releases = dir.path().join("deploy-releases");
    let home = releases.join(&model);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("model.onnx"), ONNX).unwrap();
    std::fs::write(home.join(&release_name), &bundle).unwrap();
    let open_blob = std::fs::File::open(home.join("model.onnx")).unwrap();
    let open_bundle = std::fs::File::open(home.join(&release_name)).unwrap();
    let reused = derive_release(&releases, &model, &package).unwrap();
    same_release(&reference, &reused);
    assert_eq!(std::fs::read(home.join(&release_name)).unwrap(), bundle);
    drop((open_blob, open_bundle));

    // A file at the target with other bytes is never replaced.
    for name in [release_name.as_str(), "model.onnx"] {
        let releases = dir.path().join(format!("tampered-{}", &name[..5]));
        let home = releases.join(&model);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(name), b"other bytes").unwrap();
        let refused = derive_release(&releases, &model, &package);
        assert!(
            matches!(refused, Err(DeriveError::Conflict { .. })),
            "{name}: {refused:?}"
        );
        assert_eq!(
            std::fs::read(home.join(name)).unwrap(),
            b"other bytes",
            "{name} was replaced"
        );
    }
}
