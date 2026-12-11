//! `FleetModels::gate` is the only way to a model's bytes, so no other code may name the artifact
//! directory or build a path under `blobs/`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ARTIFACT_DIR: &str = "model-artifacts";

/// The `Config` literals that name the artifact directory, with how many each file holds.
const ARTIFACT_DIR_ALLOWED: &[(&str, usize)] = &[
    ("apps/simi-gcs/src/main.rs", 2),
    ("apps/simi-gcs/src/assembly/stream.rs", 1),
];

/// `world-api`'s own package format names `blobs/sha256/`.
const BLOBS_ALLOWED_UNDER: &str = "crates/world-api/";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/fleet-models sits two levels below the repository root")
        .to_path_buf()
}

fn rust_files(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if path.is_dir() {
            let name = path.file_name().unwrap();
            if name == "target" || name == "node_modules" || relative == "crates/fleet-models" {
                continue;
            }
            rust_files(&path, root, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push((relative, path));
        }
    }
}

#[test]
fn blob_paths_come_only_from_the_gate() {
    let root = repo_root();
    let mut files = Vec::new();
    for top in ["apps", "crates"] {
        rust_files(&root.join(top), &root, &mut files);
    }
    assert!(
        files
            .iter()
            .any(|(relative, _)| relative == "apps/simi-gcs/src/main.rs"),
        "the scan reaches the assembly"
    );

    let allowed: BTreeMap<&str, usize> = ARTIFACT_DIR_ALLOWED.iter().copied().collect();
    let mut found: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut blobs = Vec::new();
    for (relative, path) in &files {
        let text = std::fs::read_to_string(path).unwrap();
        for (index, line) in text.lines().enumerate() {
            let number = index + 1;
            for _ in line.matches(ARTIFACT_DIR) {
                found.entry(relative.clone()).or_default().push(number);
            }
            if !relative.starts_with(BLOBS_ALLOWED_UNDER)
                && (line.contains("\"blobs\"") || line.contains("\"blobs/"))
            {
                blobs.push(format!("{relative}:{number}"));
            }
        }
    }

    let mut wrong = Vec::new();
    for (relative, lines) in &found {
        let expected = allowed.get(relative.as_str()).copied().unwrap_or(0);
        if lines.len() != expected {
            let at: Vec<String> = lines.iter().map(|n| format!("{relative}:{n}")).collect();
            wrong.push(format!(
                "{relative} names {ARTIFACT_DIR} {} times, {expected} allowed ({})",
                lines.len(),
                at.join(", ")
            ));
        }
    }
    for (relative, expected) in &allowed {
        if !found.contains_key(*relative) {
            wrong.push(format!(
                "{relative} names {ARTIFACT_DIR} 0 times, {expected} expected"
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "only the Config literals may name the artifact directory; ask FleetModels::gate for a \
         model's bytes:\n{}",
        wrong.join("\n")
    );
    assert!(
        blobs.is_empty(),
        "a \"blobs\" path literal outside fleet-models and world-api; ask FleetModels::gate for a \
         model's bytes:\n{}",
        blobs.join("\n")
    );
}
