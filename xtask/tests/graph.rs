use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn real_table() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../parity/crate_graph.toml")
}

fn graph(manifest: &Path, table: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("graph")
        .arg("--manifest-path")
        .arg(manifest)
        .arg("--table")
        .arg(table)
        .output()
        .expect("xtask runs")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn graph_rejects_unlisted_edge() {
    let manifest = fixtures().join("unlisted-edge/Cargo.toml");
    let output = graph(&manifest, &real_table());

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("ops-vehicle -> fleet-registry is not allowed (allowed: ops-api, simi-geo"),
        "{stderr}"
    );
}

#[test]
fn graph_allows_dev_dependency_fixture() {
    let dir = fixtures().join("dev-dependency");
    let output = graph(&dir.join("Cargo.toml"), &dir.join("crate_graph.toml"));

    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn graph_rejects_dev_dependency_outside_dev_list() {
    let manifest = fixtures().join("dev-dependency/Cargo.toml");
    let output = graph(&manifest, &real_table());

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("ops-vehicle -> fleet-registry (dev-dependency) is not allowed"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn graph_rejects_member_missing_from_table() {
    let dir = fixtures().join("dev-dependency");
    let output = graph(
        &dir.join("Cargo.toml"),
        &dir.join("crate_graph_missing_member.toml"),
    );

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("fleet-registry is a workspace member but has no entry"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn graph_passes_on_real_workspace() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.toml");
    let output = graph(&root, &real_table());

    assert!(output.status.success(), "{}", stderr(&output));
}
