//! `cargo xtask guard-sites` (G5-30, spec appendix B rows B1 to B4 of the design).
//!
//! The fixture `tests/fixtures/guard-sites/clean` is a small workspace that passes: an `ops-api`
//! with five sites, `FenceUpload` and `ParamWrite` called from `pilot` and tested there (one test
//! in a test target, one in a `#[cfg(test)]` module), `AssistantCardExecute` tested through a
//! `#[path]` module and never called (delegated), `ShellQuit` and `Upgrade` neither (pending).
//! Each case copies it, changes one thing, and expects the refusal that thing earns.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use ops_api::GuardSite;

fn clean() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/guard-sites/clean")
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "Cargo.lock" || name == "target" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to.join(&name));
        } else {
            fs::copy(entry.path(), to.join(&name)).unwrap();
        }
    }
}

/// The clean fixture copied to a directory of its own, then each edit applied: a path inside the
/// workspace and its new content, or `None` to delete the file.
fn workspace(case: &str, edits: &[(&str, Option<&str>)]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("guard-sites")
        .join(case);
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    copy_dir(&clean(), &root);
    for (path, content) in edits {
        let path = root.join(path);
        match content {
            Some(content) => {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, content).unwrap();
            }
            None => fs::remove_file(&path).unwrap(),
        }
    }
    root
}

fn guard_sites(manifest: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("guard-sites")
        .arg("--manifest-path")
        .arg(manifest)
        .output()
        .expect("xtask runs")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The unchanged fixture passes, so every refusal below comes from its one change.
fn clean_passes(case: &str) {
    let output = guard_sites(&workspace(case, &[]).join("Cargo.toml"));
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

fn refused(case: &str, edits: &[(&str, Option<&str>)], problems: &[&str]) {
    let output = guard_sites(&workspace(case, edits).join("Cargo.toml"));
    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{case}: {stderr}");
    for problem in problems {
        assert!(stderr.contains(problem), "{case}: {problem}: {stderr}");
    }
}

const FENCE_TEST: &str = "pilot/tests/fence.rs";
const PARAMS: &str = "pilot/src/params.rs";

/// `params.rs` with no reference to `GuardSite::ParamWrite` outside test code.
const PARAMS_UNCALLED: &str = "use ops_api::guard::ArmedGuard;

pub fn write(guard: &ArmedGuard) -> bool {
    let _ = guard;
    true
}
";

const LIVE_PARAM_TEST: &str = "use ops_api::guard::{ArmedGuard, GuardSite};

#[test]
fn b_site_param_write() {
    assert!(ArmedGuard.check(GuardSite::ParamWrite));
}
";

/// Design B1, invariant I5.
#[test]
fn guard_sites_dead_test_fails() {
    clean_passes("dead-test-clean");
    let problem = ["FenceUpload has no live test"];

    let absent = "#[test]
fn fence_upload_refuses() {
    assert!(pilot::fence::upload(&ops_api::guard::ArmedGuard));
}
";
    refused("dead-test-absent", &[(FENCE_TEST, Some(absent))], &problem);

    let ignored = "#[test]
#[ignore]
fn b_site_fence_upload() {
    assert!(pilot::fence::upload(&ops_api::guard::ArmedGuard));
}
";
    refused(
        "dead-test-ignored",
        &[(FENCE_TEST, Some(ignored))],
        &problem,
    );

    let not_a_test = "#[allow(dead_code)]
fn b_site_fence_upload() {
    assert!(pilot::fence::upload(&ops_api::guard::ArmedGuard));
}
";
    refused(
        "dead-test-no-attribute",
        &[(FENCE_TEST, Some(not_a_test))],
        &problem,
    );

    let live = "#[test]
fn b_site_fence_upload() {
    assert!(pilot::fence::upload(&ops_api::guard::ArmedGuard));
}
";
    refused(
        "dead-test-unreached-file",
        &[
            (FENCE_TEST, None),
            ("pilot/tests/orphan/fence.rs", Some(live)),
        ],
        &problem,
    );
}

/// Design B2, invariants I5 and I6.
#[test]
fn guard_sites_real_repo_passes() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.toml");
    let output = guard_sites(&manifest);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<(String, &str)> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let site: String = line
                .trim_start()
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect();
            (site, line)
        })
        .collect();
    let mut printed: Vec<&str> = lines.iter().map(|(site, _)| site.as_str()).collect();
    printed.sort_unstable();
    let compiled: BTreeSet<String> = GuardSite::ALL
        .iter()
        .map(|site| format!("{site:?}"))
        .collect();
    let compiled: Vec<&str> = compiled.iter().map(String::as_str).collect();
    assert_eq!(printed, compiled, "{stdout}");

    for (site, line) in &lines {
        match site.as_str() {
            "ShellQuit" => {
                assert_eq!(line.matches("pending G8-05").count(), 2, "{line}");
            }
            "Upgrade" => {
                assert_eq!(line.matches("pending G8-06").count(), 2, "{line}");
            }
            "AssistantCardExecute" => {
                assert!(line.contains("delegated"), "{line}");
                assert!(!line.contains("pending"), "{line}");
            }
            _ => {
                assert!(!line.contains("pending"), "{line}");
                assert!(!line.contains("delegated"), "{line}");
            }
        }
    }
}

/// Design B3, invariant I6.
#[test]
fn guard_sites_test_only_reference_is_not_a_caller() {
    clean_passes("test-only-clean");
    let problem = ["ParamWrite has no product caller"];

    let cfg_test_item = format!(
        "{PARAMS_UNCALLED}
#[cfg(test)]
const SITE: ops_api::guard::GuardSite = ops_api::guard::GuardSite::ParamWrite;

#[cfg(test)]
mod tests {{
    #[test]
    fn b_site_param_write() {{
        assert!(ops_api::guard::ArmedGuard.check(super::SITE));
    }}
}}
"
    );
    refused(
        "test-only-cfg-item",
        &[(PARAMS, Some(&cfg_test_item))],
        &problem,
    );

    let cfg_test_module = format!(
        "{PARAMS_UNCALLED}
#[cfg(test)]
mod tests {{
    use ops_api::guard::{{ArmedGuard, GuardSite}};

    #[test]
    fn b_site_param_write() {{
        assert!(ArmedGuard.check(GuardSite::ParamWrite));
    }}
}}
"
    );
    refused(
        "test-only-cfg-module",
        &[(PARAMS, Some(&cfg_test_module))],
        &problem,
    );

    let path_module = format!(
        "{PARAMS_UNCALLED}
#[cfg(test)]
#[path = \"params_tests.rs\"]
mod tests;
"
    );
    refused(
        "test-only-path-module",
        &[
            (PARAMS, Some(&path_module)),
            ("pilot/src/params_tests.rs", Some(LIVE_PARAM_TEST)),
        ],
        &problem,
    );

    refused(
        "test-only-tests-dir",
        &[
            (PARAMS, Some(PARAMS_UNCALLED)),
            ("pilot/tests/params.rs", Some(LIVE_PARAM_TEST)),
        ],
        &problem,
    );
}

/// Design B4, invariant I7.
#[test]
fn guard_sites_stale_exemption_fails() {
    clean_passes("stale-exemption-clean");
    let lib = |extra: &str| {
        format!(
            "use ops_api::guard::GuardSite;

pub mod fence;
pub mod params;

{extra}"
        )
    };

    refused(
        "stale-pending-test",
        &[(
            "pilot/tests/shell.rs",
            Some(
                "use ops_api::guard::{ArmedGuard, GuardSite};

#[test]
fn b_site_shell_quit() {
    assert!(ArmedGuard.check(GuardSite::ShellQuit));
}
",
            ),
        )],
        &["remove ShellQuit from PENDING_TESTS"],
    );

    let upgrade = lib("pub fn upgrade_site() -> GuardSite {
    GuardSite::Upgrade
}
");
    refused(
        "stale-pending-caller",
        &[("pilot/src/lib.rs", Some(&upgrade))],
        &["remove Upgrade from PENDING_CALLERS"],
    );

    let card = lib("pub fn card_site() -> GuardSite {
    GuardSite::AssistantCardExecute
}
");
    refused(
        "stale-delegated",
        &[("pilot/src/lib.rs", Some(&card))],
        &["remove AssistantCardExecute from DELEGATED"],
    );

    let guard = fs::read_to_string(clean().join("ops-api/src/guard.rs")).unwrap();
    let without_upgrade = guard.replace("    Upgrade => GuardPolicy::Maintenance,\n", "");
    assert_ne!(without_upgrade, guard, "the fixture declares Upgrade");
    refused(
        "stale-no-site",
        &[("ops-api/src/guard.rs", Some(&without_upgrade))],
        &[
            "remove Upgrade from PENDING_TESTS",
            "remove Upgrade from PENDING_CALLERS",
        ],
    );
}
