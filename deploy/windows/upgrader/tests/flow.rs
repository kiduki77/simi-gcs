//! G8-06 frozen acceptance tests, upgrader side: design rows W1 and U1 to U18 on a fake GCS PC
//! (`support`). Every wait runs on the fake clock, so no test depends on how fast the machine
//! is; each test also checks invariant I1 over every call the flow made.

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
use std::time::Duration;

use serde_json::json;
use simi_upgrader::host::{ExitCode, MsiAction, StartType};
use simi_upgrader::wire::{Blocker, Reason, Verdict, parse_check};
use simi_upgrader::{Command, OutcomeKind, Phase, Step};
use support::*;

const LOCAL_ONLY: &str = r#"{"code":"upgrade_check_local_only","status":403,"params":{}}"#;
const EMPTY_BLOCKED: &str = r#"{"verdict":"blocked","blockers":[],"links_settling":false}"#;

fn blocked_once_cleared(call: CheckCall) -> Answer {
    if call.n == 0 {
        Answer::Fixture("clear.json")
    } else {
        Answer::Fixture("blocked.json")
    }
}

/// W1: only a 200 `clear` passes; a `blocked` keeps its blockers in order.
#[test]
fn the_upgrader_reads_the_server_fixtures() {
    let parse = |name: &str| parse_check(200, fixture(name).as_bytes());
    assert_eq!(parse("clear.json"), Ok(Verdict::Clear));
    assert_eq!(
        parse("blocked.json"),
        Ok(Verdict::Blocked {
            blockers: vec![
                Blocker {
                    sysid: 2,
                    name: "정찰2".into(),
                    reason: Reason::Armed,
                },
                Blocker {
                    sysid: 5,
                    name: "5".into(),
                    reason: Reason::LinkLost,
                },
            ],
            links_settling: false,
        })
    );
    assert_eq!(
        parse("settling.json"),
        Ok(Verdict::Blocked {
            blockers: vec![],
            links_settling: true,
        })
    );
    let every_reason = r#"{"verdict":"blocked","blockers":[
        {"sysid":3,"name":"3","reason":"armed_unknown"},
        {"sysid":4,"name":"정찰4","reason":"stale"}],"links_settling":true}"#;
    assert_eq!(
        parse_check(200, every_reason.as_bytes()),
        Ok(Verdict::Blocked {
            blockers: vec![
                Blocker {
                    sysid: 3,
                    name: "3".into(),
                    reason: Reason::ArmedUnknown,
                },
                Blocker {
                    sysid: 4,
                    name: "정찰4".into(),
                    reason: Reason::Stale,
                },
            ],
            links_settling: true,
        })
    );

    let clear = fixture("clear.json");
    let refused = [
        (403, LOCAL_ONLY, "403 local only"),
        (403, clear.as_str(), "a clear body with 403"),
        (
            200,
            EMPTY_BLOCKED,
            "blocked with no blocker and settled links",
        ),
        (
            200,
            r#"{"verdict":"blocked","blockers":[{"sysid":2,"name":"2","reason":"flying"}],"links_settling":false}"#,
            "an unknown reason",
        ),
        (200, r#"{"verdict":"proceed"}"#, "an unknown verdict"),
    ];
    for (status, body, case) in refused {
        assert!(
            parse_check(status, body.as_bytes()).is_err(),
            "{case} is not an answer"
        );
    }
}

/// U1, invariant I1: anything but a parsed `clear` refuses, and a first-check refusal comes
/// before any copy.
#[test]
fn only_a_clear_check_passes() {
    type Script = fn(CheckCall) -> Answer;
    let cases: [(&str, Script, &str, bool); 9] = [
        (
            "blocked",
            |_| Answer::Fixture("blocked.json"),
            "upgrade_blocked",
            true,
        ),
        (
            "settling past the retry",
            |_| Answer::Fixture("settling.json"),
            "upgrade_blocked",
            true,
        ),
        (
            "connection refused",
            |_| Answer::Refused,
            "gcs_unreachable",
            true,
        ),
        (
            "404",
            |_| {
                Answer::Reply(
                    404,
                    r#"{"code":"not_found","status":404,"params":{}}"#.into(),
                )
            },
            "gcs_unreachable",
            true,
        ),
        (
            "500",
            |_| Answer::Reply(500, String::new()),
            "gcs_unreachable",
            true,
        ),
        (
            "not JSON",
            |_| Answer::Reply(200, "<html>".into()),
            "gcs_unreachable",
            true,
        ),
        (
            "403",
            |_| Answer::Reply(403, LOCAL_ONLY.into()),
            "gcs_unreachable",
            true,
        ),
        (
            "blocked with nothing named",
            |_| Answer::Reply(200, EMPTY_BLOCKED.into()),
            "gcs_unreachable",
            true,
        ),
        (
            "second check blocked",
            blocked_once_cleared,
            "upgrade_blocked",
            false,
        ),
    ];
    for (case, script, code, first) in cases {
        let world = World::new();
        world.m().checks = Box::new(script);
        let before = world.var_snapshot();
        let (_, pid) = world.m().running().unwrap();

        let outcome = world.upgrade();
        world.assert_outcome(&outcome, OutcomeKind::Refused, Some(code));
        match case {
            "blocked" | "second check blocked" => {
                let blocked = fixture_json("blocked.json");
                assert_eq!(outcome.params["blockers"], blocked["blockers"], "{case}");
                assert_eq!(outcome.params["links_settling"], false, "{case}");
            }
            "settling past the retry" => {
                assert_eq!(outcome.params["blockers"], json!([]), "{case}");
                assert_eq!(outcome.params["links_settling"], true, "{case}");
            }
            _ => {}
        }
        let m = world.m();
        assert_eq!(m.running(), Some((N, pid)), "{case}: the same GCS runs");
        assert_eq!(m.start_type(), Some(StartType::Auto), "{case}");
        assert_eq!(m.stops(), 0, "{case}");
        assert!(
            !m.log
                .iter()
                .any(|call| matches!(call, Call::Msiexec { .. })),
            "{case}: no msiexec"
        );
        if first {
            assert!(
                !m.log
                    .iter()
                    .any(|call| matches!(call, Call::Extract { .. })),
                "{case}: no extract before the first check passes"
            );
            assert_eq!(world.kept_releases(), Vec::<String>::new(), "{case}");
        }
        m.assert_invariants();
        drop(m);
        assert!(
            !world.releases_dir().join(N1).exists(),
            "{case}: the staged N+1 is removed"
        );
        assert_eq!(
            world.var_snapshot(),
            before,
            "{case}: var/ outside upgrade/"
        );
    }
}

/// U2, invariant I1: the second check runs after the proof and the disable, right before STOP.
#[test]
fn the_check_repeats_right_before_stop() {
    let world = World::new();
    world.m().checks = Box::new(blocked_once_cleared);
    let (_, pid) = world.m().running().unwrap();

    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Refused, Some("upgrade_blocked"));
    let m = world.m();
    let checks: Vec<usize> = m
        .log
        .iter()
        .enumerate()
        .filter(|(_, call)| matches!(call, Call::Get { request, .. } if request.path == CHECK_PATH))
        .map(|(at, _)| at)
        .collect();
    let last_extract = m
        .log
        .iter()
        .rposition(|call| matches!(call, Call::Extract { .. }))
        .expect("the releases were proven");
    let disabled = m
        .log
        .iter()
        .position(|call| *call == Call::SetStartType(StartType::Disabled))
        .expect("the start type was disabled before the second check");
    let second = *checks.last().unwrap();
    assert!(checks.len() >= 2, "{checks:?}");
    assert!(
        checks[0] < last_extract,
        "the first check precedes the proof"
    );
    assert!(last_extract < second && disabled < second, "{:#?}", m.log);
    assert_eq!(m.stops(), 0);
    assert_eq!(m.running(), Some((N, pid)));
    assert_eq!(m.start_type(), Some(StartType::Auto), "restored as found");
    m.assert_invariants();
}

/// U3, invariant I1: a cleanly stopped GCS upgrades with no guard, after the start type is
/// disabled and the state read again; a GCS the shell starts meanwhile takes the running path.
#[test]
fn a_stopped_gcs_upgrades_without_stopping_anything() {
    let world = World::new();
    world.m().halt(NO_ERROR);
    let mut guards = Vec::new();
    let mut hook = |_: Step| {
        if let Some(journal) = world.journal() {
            guards.push(journal["guard"].clone());
        }
    };
    let outcome = world.run_hooked(&world.upgrade_command(), &mut hook);
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
    assert!(!guards.is_empty(), "the journal was written during the run");
    assert!(
        guards.iter().all(|guard| *guard == "gcs_not_running"),
        "{guards:?}"
    );
    let m = world.m();
    assert_eq!(m.stops(), 0);
    let disabled = m
        .log
        .iter()
        .position(|call| *call == Call::SetStartType(StartType::Disabled))
        .expect("disabled");
    let install = m
        .log
        .iter()
        .position(|call| matches!(call, Call::Msiexec { .. }))
        .unwrap();
    assert!(
        m.log[disabled..install].contains(&Call::Query),
        "the state is read again after the disable"
    );
    m.assert_invariants();
    drop(m);
    world.assert_tree(&payload(N1));

    let world = World::new();
    world.m().halt(NO_ERROR);
    world.m().on_query = Some(Box::new(Machine::shell_start));
    world.m().checks = Box::new(|_| Answer::Fixture("blocked.json"));
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Refused, Some("upgrade_blocked"));
    let m = world.m();
    assert_eq!(m.stops(), 0);
    assert!(m.running().is_some(), "the shell's start is left running");
    assert_eq!(m.start_type(), Some(StartType::Auto));
    assert_eq!(
        m.msiexec_calls(MsiAction::Install),
        Vec::<std::path::PathBuf>::new()
    );
    m.assert_invariants();
}

/// U3b, invariant I1: a GCS stopped by a failure or for a restart is about to come back, so it is
/// refused, and nothing but queries reaches the SCM.
#[test]
fn a_restarting_gcs_is_not_a_stopped_gcs() {
    let mut exit_codes = Vec::new();
    for exit in [
        FAILED,
        RESTART,
        ExitCode::Win32(1067),
        ExitCode::Win32(1077),
    ] {
        let world = World::new();
        world.m().halt(exit);
        let before = world.var_snapshot();

        let outcome = world.upgrade();
        world.assert_outcome(&outcome, OutcomeKind::Refused, Some("gcs_restarting"));
        assert!(
            !outcome.params["exit_code"].is_null(),
            "{exit:?}: {outcome:?}"
        );
        exit_codes.push(outcome.params["exit_code"].clone());
        let m = world.m();
        assert_eq!(m.start_type(), Some(StartType::Auto), "{exit:?}");
        assert!(
            !m.log.iter().any(Call::changes_something),
            "{exit:?}: {:#?}",
            m.log
        );
        drop(m);
        assert_eq!(world.var_snapshot(), before, "{exit:?}");
    }
    let distinct: BTreeSet<String> = exit_codes.iter().map(ToString::to_string).collect();
    assert_eq!(distinct.len(), 4, "each exit code is named: {exit_codes:?}");
}

/// U4, invariant I2: both releases are proven, and space and order checked, before anything
/// stops.
#[test]
fn releases_are_proven_before_any_stop() {
    let refuse = |world: &World, command: &Command, code: &str| {
        let (_, pid) = world.m().running().unwrap();
        let outcome = world.run(command);
        world.assert_outcome(&outcome, OutcomeKind::Refused, Some(code));
        let m = world.m();
        assert_eq!(m.stops(), 0, "{code}");
        assert_eq!(m.running(), Some((N, pid)), "{code}");
        assert_eq!(m.start_type(), Some(StartType::Auto), "{code}");
        assert!(
            !m.log
                .iter()
                .any(|call| matches!(call, Call::Msiexec { .. })),
            "{code}"
        );
        m.assert_invariants();
        drop(m);
        assert!(
            !world.releases_dir().join(N1).exists(),
            "{code}: the staged N+1 is removed"
        );
        outcome
    };

    let world = World::new();
    refuse(
        &world,
        &world.upgrade_to(N1, None),
        "previous_release_needed",
    );

    let world = World::new();
    let other_build = payload_built(N, "another-build");
    write_release(&world.usb, N, &other_build, &other_build[MANIFEST]);
    refuse(
        &world,
        &world.upgrade_command(),
        "previous_release_mismatch",
    );

    let world = World::new();
    let mut tampered = payload(N1);
    let manifest = tampered[MANIFEST].clone();
    tampered.insert("simi-gcs.exe".into(), b"simi-gcs.exe tampered".to_vec());
    write_release(&world.usb, N1, &tampered, &manifest);
    let offered = refuse(&world, &world.upgrade_command(), "release_corrupt");
    assert_eq!(offered.params["path"], "simi-gcs.exe");

    let world = World::new();
    let mut tampered = payload(N);
    let manifest = tampered[MANIFEST].clone();
    tampered.insert(
        "mediamtx/mediamtx.exe".into(),
        b"mediamtx tampered".to_vec(),
    );
    write_release(&world.usb, N, &tampered, &manifest);
    let previous = refuse(&world, &world.upgrade_command(), "release_corrupt");
    assert_eq!(previous.params["path"], "mediamtx/mediamtx.exe");
    assert!(!previous.params["release"].is_null(), "{previous:?}");
    assert_ne!(
        previous.params["release"], offered.params["release"],
        "release_corrupt names which release"
    );

    for older in [N, "1.8.3"] {
        let world = World::new();
        if older != N {
            world.release(older);
        }
        let outcome = refuse(&world, &world.upgrade_to(older, Some(N)), "not_newer");
        assert_eq!(outcome.params["installed"], N);
        assert_eq!(outcome.params["offered"], older);
    }

    let world = World::new();
    world.m().free = 1000;
    let outcome = refuse(&world, &world.upgrade_command(), "insufficient_disk_space");
    assert_eq!(outcome.params["free_bytes"], 1000);
    assert!(
        outcome.params["needed_bytes"]
            .as_u64()
            .is_some_and(|needed| needed > 1000),
        "{outcome:?}"
    );
}

/// U5, invariant I6: a lock someone else holds, or a restore waiting for the next start, after
/// STOP puts the GCS back as found and takes no copy.
#[test]
fn a_lock_or_pending_restore_after_stop_aborts() {
    let world = World::new();
    world.m().grab_lock_on_exit = true;
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Aborted, Some("gcs_lock_held"));
    let m = world.m();
    assert_eq!(m.stops(), 1);
    let stop = m
        .log
        .iter()
        .position(|call| matches!(call, Call::Stop { .. }))
        .unwrap();
    assert!(
        m.log[stop..].contains(&Call::Start),
        "started again, as found"
    );
    assert_eq!(m.start_type(), Some(StartType::Auto));
    assert!(
        !m.log
            .iter()
            .any(|call| matches!(call, Call::Msiexec { .. }))
    );
    m.assert_invariants();
    drop(m);
    assert_eq!(world.copies(), Vec::<std::path::PathBuf>::new());

    let world = World::new();
    let pending = world.var().join("restore/pending.json");
    let planted = pending.clone();
    world.m().on_stop = Some(Box::new(move |_: &mut Machine| {
        fs::create_dir_all(planted.parent().unwrap()).unwrap();
        fs::write(&planted, r#"{"backup":"b1"}"#).unwrap();
    }));
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Aborted, Some("restore_pending"));
    assert_eq!(
        fs::read_to_string(&pending).unwrap(),
        r#"{"backup":"b1"}"#,
        "the pending restore is kept for the next start"
    );
    let m = world.m();
    assert_eq!(m.stops(), 1);
    assert_eq!(m.start_type(), Some(StartType::Auto));
    assert_eq!(m.running().map(|(version, _)| version), Some(N));
    assert!(
        !m.log
            .iter()
            .any(|call| matches!(call, Call::Msiexec { .. }))
    );
    m.assert_invariants();
    drop(m);
    assert_eq!(world.copies(), Vec::<std::path::PathBuf>::new());
}

/// U6: N+1 comes up with its tree, the kept release moves to N+1, and the next upgrade needs no
/// `--previous`. A 3010 that left only the shell for the reboot still upgrades.
#[test]
fn a_good_release_upgrades() {
    let world = World::new();
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
    assert!(!outcome.reboot_required);
    assert_eq!(outcome.stops_sent, 1);
    world.assert_tree(&payload(N1));
    world.assert_runs(N1);
    assert_eq!(world.db_rows(), ["patrol"]);
    assert_eq!(world.kept_releases(), [N1], "N's copy is removed");
    let first = world.last_upgrade_dir();
    assert!(first.is_dir());
    world.m().assert_invariants();

    world.release(N2);
    let outcome = world.run(&world.upgrade_to(N2, None));
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
    world.assert_tree(&payload(N2));
    world.assert_runs(N2);
    assert_eq!(world.kept_releases(), [N2]);
    let second = world.last_upgrade_dir();
    assert_ne!(first, second);
    assert!(second.is_dir(), "this upgrade's dir is kept");
    assert!(!first.exists(), "the older upgrade's dir is removed");
    world.m().assert_invariants();

    let world = World::new();
    world.m().install_scripts.insert(
        N1,
        [MsiScript::Installs {
            code: 3010,
            stale: vec!["simi-gcs-shell.exe".into()],
        }]
        .into(),
    );
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
    assert!(outcome.reboot_required);
    let mut expected = payload(N1);
    expected.insert(
        "simi-gcs-shell.exe".into(),
        payload(N)["simi-gcs-shell.exe"].clone(),
    );
    world.assert_tree(&expected);
    world.assert_runs(N1);
    world.m().assert_invariants();
}

fn failing_n1(world: &World) {
    let mut m = world.m();
    m.behaviours
        .insert(N1, vec![Behaviour::FailsAfter(Duration::from_secs(3))]);
    m.writes_on_start.push(N1);
}

/// U7, invariants I1 and I3: an N+1 that never answers is never sent STOP; it is kept from
/// restarting, removed once it stopped by itself, and N comes back over the copy.
#[test]
fn a_new_version_that_never_answers_rolls_back() {
    let world = World::new();
    failing_n1(&world);
    let outcome = world.upgrade();
    world.assert_back_on_n(&outcome);
    assert_eq!(outcome.stops_sent, 1);
    assert_eq!(
        world.m().starts_of(N1),
        1,
        "disabled before the SCM's restart"
    );
    assert_kept_aside(&world);

    let world = World::new();
    failing_n1(&world);
    world.m().restart_delay = Duration::ZERO;
    let outcome = world.upgrade();
    world.assert_back_on_n(&outcome);
    assert_eq!(outcome.stops_sent, 1);
    let by: Vec<StartedBy> = world
        .m()
        .starts
        .iter()
        .filter(|started| started.version == N1)
        .map(|started| started.by)
        .collect();
    assert_eq!(
        by,
        [StartedBy::Msi, StartedBy::FailureRestart],
        "the PID changed once, then the start type was disabled"
    );
    assert_kept_aside(&world);

    let world = World::new();
    failing_n1(&world);
    world.m().install_scripts.insert(
        N1,
        [MsiScript::Installs {
            code: 3010,
            stale: vec!["simi-gcs.exe".into()],
        }]
        .into(),
    );
    let outcome = world.upgrade();
    world.assert_back_on_n(&outcome);
    assert_eq!(outcome.stops_sent, 1);
}

/// What N+1 wrote is in `failed/`, and N+1 was removed only after it stopped.
fn assert_kept_aside(world: &World) {
    let failed = world.last_upgrade_dir().join("failed");
    let wal = fs::read_to_string(failed.join("gcs.db-wal")).expect("N+1's WAL is kept");
    assert_eq!(wal, format!("wal left by {N1}"));
    let rows = World::rows(&failed.join("gcs.db"));
    assert!(rows.contains(&format!("from {N1}")), "{rows:?}");
    let m = world.m();
    let install = m
        .log
        .iter()
        .position(|call| {
            matches!(
                call,
                Call::Msiexec {
                    action: MsiAction::Install,
                    ..
                }
            )
        })
        .unwrap();
    assert!(
        !m.log[install..]
            .iter()
            .any(|call| matches!(call, Call::Stop { .. })),
        "no STOP after N+1 was installed"
    );
    let uninstalls = m.msiexec_calls(MsiAction::Uninstall);
    assert_eq!(uninstalls.len(), 1, "{uninstalls:?}");
    assert!(uninstalls[0].starts_with(world.releases_dir().join(N1)));
}

/// U8, invariant I3: a failed N+1 MSI converges to N over the copy, whether the MSI put N back
/// itself or left nothing installed.
#[test]
fn a_failed_msi_rolls_back_from_either_state() {
    for code in [1603, 1602] {
        for keeps_n in [true, false] {
            let world = World::new();
            let script = if keeps_n {
                MsiScript::FailsKeepingPrevious(code)
            } else {
                MsiScript::FailsRemovingPrevious(code)
            };
            world.m().install_scripts.insert(N1, [script].into());
            let outcome = world.upgrade();
            world.assert_back_on_n(&outcome);
            let reinstalls = world.m().installs_of(N);
            assert_eq!(
                reinstalls,
                usize::from(!keeps_n),
                "{code}, N kept: {keeps_n}: N is reinstalled only when it is gone"
            );
        }
    }
}

fn record_steps(world: &World) -> (OutcomeKind, Vec<Step>) {
    let mut steps = Vec::new();
    let outcome = world.run_hooked(&world.upgrade_command(), &mut |step| steps.push(step));
    (outcome.outcome, steps)
}

/// U9, invariants I3 and I4: a process dropped at any step resumes to one complete version, and
/// the copy outlives every step that put the data at risk.
#[test]
fn a_crash_at_any_step_resumes_to_one_version() {
    let world = World::new();
    fs::create_dir_all(world.upgrade_dir()).unwrap();
    world
        .m()
        .sddl
        .insert(world.upgrade_dir(), PROTECTED.to_owned());
    fs::write(world.upgrade_dir().join("journal.json"), "{\"phase\":").unwrap();
    for command in [world.upgrade_command(), Command::Resume] {
        let outcome = world.run(&command);
        assert_returned(&outcome, OutcomeKind::Stuck, Some("journal_unreadable"));
        assert_eq!(world.journal_bytes().unwrap(), b"{\"phase\":");
        let m = world.m();
        assert!(!m.log.iter().any(Call::changes_something), "{:#?}", m.log);
        assert_eq!(m.running().map(|(version, _)| version), Some(N));
    }

    for rollback in [false, true] {
        let scenario = |world: &World| {
            if rollback {
                failing_n1(world);
            }
        };
        let recorded = World::new();
        scenario(&recorded);
        let (kind, steps) = record_steps(&recorded);
        let finished = if rollback {
            OutcomeKind::RolledBack
        } else {
            OutcomeKind::Upgraded
        };
        assert_eq!(kind, finished);
        let phases: BTreeSet<Phase> = steps.iter().map(|step| step.phase).collect();
        let mut needed = BTreeSet::from([
            Phase::Prepared,
            Phase::Stopping,
            Phase::Stopped,
            Phase::Copied,
            Phase::Installing,
            Phase::Verifying,
        ]);
        if rollback {
            needed.insert(Phase::RollingBack);
        }
        assert!(
            phases.is_superset(&needed),
            "hooks in every phase: {phases:?}"
        );

        for (at, step) in steps.iter().enumerate() {
            let case = format!("rollback {rollback}, crash at {step:?} (#{at})");
            let world = World::new();
            scenario(&world);
            let mut calls = 0;
            let mut installed_n1 = false;
            let crashed = catch_unwind(AssertUnwindSafe(|| {
                world.run_hooked(&world.upgrade_command(), &mut |_| {
                    if calls == at {
                        installed_n1 = world.m().installs_of(N1) > 0;
                        panic_any(Crash);
                    }
                    calls += 1;
                })
            }));
            let Err(panic) = crashed else {
                panic!("{case}: the run never reached the step");
            };
            assert!(panic.is::<Crash>(), "{case}: the flow panicked itself");
            let journal = world
                .journal()
                .unwrap_or_else(|| panic!("{case}: no journal"));
            if installed_n1 {
                assert!(!world.copies().is_empty(), "{case}: the copy exists");
            }

            let again = world.upgrade();
            assert_returned(&again, OutcomeKind::Refused, Some("upgrade_unfinished"));
            assert_eq!(again.params["upgrade_id"], journal["upgrade_id"], "{case}");
            assert_eq!(
                world.journal().unwrap(),
                journal,
                "{case}: journal untouched"
            );

            let outcome = world.run(&Command::Resume);
            if !installed_n1 {
                world.assert_outcome(&outcome, OutcomeKind::Aborted, None);
                world.assert_tree(&payload(N));
                world.assert_runs(N);
                assert_eq!(world.db_rows(), ["patrol"], "{case}");
            } else if rollback {
                world.assert_back_on_n(&outcome);
            } else {
                world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
                world.assert_tree(&payload(N1));
                world.assert_runs(N1);
                assert_eq!(world.db_rows(), ["patrol"], "{case}");
            }
            let m = world.m();
            assert!(m.stops() <= 1, "{case}: {} STOPs", m.stops());
            m.assert_invariants();
        }
    }
}

/// U10, invariant I1: rollback asks an N+1 that answers, and leaves a blocked one running.
#[test]
fn rollback_never_stops_an_answering_blocked_gcs() {
    let world = World::new();
    world.m().install_scripts.insert(
        N1,
        [MsiScript::Installs {
            code: 0,
            stale: vec!["mediamtx/mediamtx.exe".into()],
        }]
        .into(),
    );
    world.m().checks = Box::new(|call| {
        if call.version == N1 {
            Answer::Fixture("blocked.json")
        } else {
            Answer::Fixture("clear.json")
        }
    });
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Stuck, None);
    assert_eq!(outcome.params["step"], "stop");
    assert_eq!(
        outcome.params["blockers"],
        fixture_json("blocked.json")["blockers"]
    );
    assert!(world.journal().is_some(), "the journal is kept");
    {
        let m = world.m();
        assert_eq!(m.stops(), 1);
        assert_eq!(m.running().map(|(version, _)| version), Some(N1));
        m.assert_invariants();
    }

    world.m().checks = Box::new(|_| Answer::Fixture("clear.json"));
    let outcome = world.run(&Command::Resume);
    world.assert_back_on_n(&outcome);
    assert_eq!(outcome.stops_sent, 2);
}

/// U11, invariant I4: a rollback that cannot finish keeps every file it would need.
#[test]
fn a_failed_rollback_keeps_everything() {
    let reinstall_fails = World::new();
    failing_n1(&reinstall_fails);
    reinstall_fails
        .m()
        .install_scripts
        .insert(N, [MsiScript::FailsKeepingPrevious(1603)].into());
    let never_answers = World::new();
    failing_n1(&never_answers);
    never_answers
        .m()
        .behaviours
        .insert(N, vec![Behaviour::Healthy, Behaviour::Silent]);

    for (case, world) in [
        ("N's reinstall fails", reinstall_fails),
        ("N never answers", never_answers),
    ] {
        let outcome = world.upgrade();
        world.assert_outcome(&outcome, OutcomeKind::Stuck, None);
        assert!(outcome.params["step"].is_string(), "{case}: {outcome:?}");
        assert!(!outcome.params["error"].is_null(), "{case}: {outcome:?}");
        assert!(world.journal().is_some(), "{case}: journal");
        let upgrade = world.last_upgrade_dir();
        assert!(upgrade.join("copy/gcs.db").is_file(), "{case}: copy");
        assert!(
            upgrade.join("failed/gcs.db").is_file(),
            "{case}: failed set"
        );
        assert!(
            world.releases_dir().join(N).is_dir(),
            "{case}: kept release"
        );
        let m = world.m();
        for log in m.msiexec_logs() {
            assert!(log.is_file(), "{case}: {} is kept", log.display());
        }
        assert_eq!(m.stops(), 1, "{case}: nothing else was stopped");
        m.assert_invariants();
    }
}

/// U12, invariant I6: a second upgrader while one runs is refused and touches nothing.
#[test]
fn one_upgrader_at_a_time() {
    let world = World::new();
    let mut seconds = Vec::new();
    let mut hook = |step: Step| {
        if step.phase != Phase::Stopped || !seconds.is_empty() {
            return;
        }
        for command in [world.upgrade_command(), Command::Resume] {
            let journal = world.journal_bytes();
            let last = fs::read(world.upgrade_dir().join("last.json")).ok();
            let calls = world.m().log.len();
            let mut second = world.host.clone();
            let outcome = simi_upgrader::run(&mut second, &world.root, &command, &mut |_| {});
            let m = world.m();
            assert!(
                !m.log[calls..].iter().any(Call::changes_something),
                "{command:?}: {:#?}",
                &m.log[calls..]
            );
            drop(m);
            assert_eq!(world.journal_bytes(), journal, "{command:?}");
            assert_eq!(
                fs::read(world.upgrade_dir().join("last.json")).ok(),
                last,
                "{command:?}"
            );
            seconds.push(outcome);
        }
    };
    let outcome = world.run_hooked(&world.upgrade_command(), &mut hook);
    assert_eq!(seconds.len(), 2, "the hook ran in the stopped phase");
    for second in &seconds {
        assert_returned(second, OutcomeKind::Refused, Some("upgrade_in_progress"));
    }
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
    world.m().assert_invariants();
}

/// U13, invariant I5: `var/upgrade/` is created protected, and refused before any change when
/// its owner or DACL is not SYSTEM and Administrators only, or something got in.
#[test]
fn upgrade_dir_stays_private() {
    let world = World::new();
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
    {
        let m = world.m();
        assert_eq!(
            m.sddl.get(&world.upgrade_dir()).map(String::as_str),
            Some(PROTECTED),
            "created protected"
        );
        let protect = m
            .log
            .iter()
            .position(|call| *call == Call::ProtectDir(world.upgrade_dir()))
            .expect("protected");
        let first_change = m.log.iter().position(Call::changes_something).unwrap();
        assert!(protect < first_change);
    }

    world.release(N2);
    let refuse = |world: &World, command: &Command, case: &str| {
        let calls = world.m().log.len();
        let outcome = world.run(command);
        assert_returned(&outcome, OutcomeKind::Refused, Some("upgrade_dir_unsafe"));
        let m = world.m();
        assert!(
            !m.log[calls..].iter().any(Call::changes_something),
            "{case}: {:#?}",
            &m.log[calls..]
        );
    };
    let to_n2 = world.upgrade_to(N2, None);
    let widened = format!("{PROTECTED}(A;OICI;0x1301bf;;;{SERVICE_SID})");
    world.m().sddl.insert(world.upgrade_dir(), widened);
    refuse(&world, &to_n2, "a widened DACL");
    let owned = format!("O:{SERVICE_SID}D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    world.m().sddl.insert(world.upgrade_dir(), owned);
    refuse(&world, &to_n2, "owned by the service");

    let world = World::new();
    fs::create_dir_all(world.upgrade_dir()).unwrap();
    assert_eq!(
        simi_upgrader::Host::dir_sddl(&mut world.host.clone(), &world.upgrade_dir()),
        Ok(inherited_sddl())
    );
    refuse(
        &world,
        &world.upgrade_command(),
        "made by the service account first",
    );

    let world = World::new();
    world.m().plant_on_protect = true;
    refuse(
        &world,
        &world.upgrade_command(),
        "an entry right after protection",
    );

    let world = World::new();
    fs::create_dir_all(world.upgrade_dir()).unwrap();
    world.m().sddl.insert(
        world.upgrade_dir(),
        "O:SYG:SYD:PAI(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)".to_owned(),
    );
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
}

/// U14, invariant I1: an N+1 that runs and never answers is never stopped; the upgrade ends
/// stuck, and `resume` finishes once it is gone.
#[test]
fn rollback_never_stops_an_unanswering_gcs() {
    let silent = World::new();
    silent.m().behaviours.insert(N1, vec![Behaviour::Silent]);
    let restarted = World::new();
    restarted.m().restart_delay = Duration::ZERO;
    restarted.m().behaviours.insert(
        N1,
        vec![
            Behaviour::FailsAfter(Duration::from_secs(3)),
            Behaviour::Silent,
        ],
    );

    for (case, world) in [
        ("N+1 never answers", silent),
        ("the restarted N+1 never exits", restarted),
    ] {
        let outcome = world.upgrade();
        world.assert_outcome(&outcome, OutcomeKind::Stuck, None);
        assert_eq!(outcome.params["step"], "stop", "{case}");
        assert_eq!(outcome.params["reason"], "never_answered", "{case}");
        assert_eq!(outcome.stops_sent, 1, "{case}");
        assert!(world.journal().is_some(), "{case}: journal");
        assert!(!world.copies().is_empty(), "{case}: copy");
        {
            let m = world.m();
            assert_eq!(m.stops(), 1, "{case}");
            assert_eq!(m.start_type(), Some(StartType::Disabled), "{case}");
            let (version, pid) = m.running().expect("left running");
            assert_eq!(version, N1, "{case}");
            assert_eq!(m.starts.last().map(|started| started.pid), Some(pid));
            m.assert_invariants();
        }

        world.m().halt(FAILED);
        let outcome = world.run(&Command::Resume);
        world.assert_back_on_n(&outcome);
        assert_eq!(outcome.stops_sent, 1, "{case}");
    }
}

/// U15, invariant I2: a release folder that changes after the proof is never installed; every
/// package the host sees is a proven copy.
#[test]
fn msiexec_runs_only_proven_copies() {
    fn tamper(usb: &std::path::Path, version: &str) {
        let mut evil = payload(version);
        evil.insert("simi-gcs.exe".into(), b"evil".to_vec());
        let manifest = manifest(version, "evil", &evil);
        evil.insert(MANIFEST.into(), manifest.clone());
        write_release(usb, version, &evil, &manifest);
    }
    let assert_proven = |world: &World| {
        let m = world.m();
        let releases = world.releases_dir();
        let packages: Vec<_> = m
            .log
            .iter()
            .filter_map(|call| match call {
                Call::Msiexec { msi, .. } | Call::Extract { msi } => Some(msi.clone()),
                _ => None,
            })
            .collect();
        assert!(!packages.is_empty());
        for msi in packages {
            assert!(
                msi.starts_with(&releases),
                "{} is a proven copy",
                msi.display()
            );
        }
    };

    let world = World::new();
    let usb = world.usb.clone();
    world.m().on_stop = Some(Box::new(move |_: &mut Machine| tamper(&usb, N1)));
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
    world.assert_tree(&payload(N1));
    assert_proven(&world);

    let world = World::new();
    failing_n1(&world);
    let usb = world.usb.clone();
    world.m().on_stop = Some(Box::new(move |_: &mut Machine| {
        tamper(&usb, N1);
        tamper(&usb, N);
    }));
    let outcome = world.upgrade();
    world.assert_back_on_n(&outcome);
    assert_proven(&world);
}

/// U16: 1618 puts N back as found without touching it; 1641 is a 3010 that is then verified.
#[test]
fn msiexec_busy_aborts_and_restart_codes_verify() {
    let world = World::new();
    world
        .m()
        .install_scripts
        .insert(N1, [MsiScript::Busy].into());
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Aborted, Some("msi_busy"));
    world.assert_tree(&payload(N));
    world.assert_runs(N);
    assert_eq!(world.db_rows(), ["patrol"]);
    {
        let m = world.m();
        assert_eq!(
            m.msiexec_calls(MsiAction::Uninstall),
            Vec::<std::path::PathBuf>::new()
        );
        assert_eq!(m.installs_of(N), 0);
        m.assert_invariants();
    }

    let world = World::new();
    world.m().install_scripts.insert(
        N1,
        [MsiScript::Installs {
            code: 1641,
            stale: vec![],
        }]
        .into(),
    );
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
    assert!(outcome.reboot_required);
    world.assert_tree(&payload(N1));
    world.m().assert_invariants();
}

/// U17, invariant I1: a pending service is judged once it is steady; a missing or misplaced one
/// is refused before any change.
#[test]
fn the_service_is_judged_only_in_a_steady_state() {
    let world = World::new();
    world
        .m()
        .pend(Pending::Start, Some(Duration::from_secs(30)));
    world.m().checks = Box::new(|_| Answer::Fixture("blocked.json"));
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Refused, Some("upgrade_blocked"));
    assert_eq!(world.m().stops(), 0);

    let world = World::new();
    world.m().pend(Pending::Stop, Some(Duration::from_secs(30)));
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Upgraded, None);
    assert_eq!(world.m().stops(), 0, "found stopping, then stopped cleanly");
    world.m().assert_invariants();

    let refused = |world: &World, code: &str| {
        let before = world.var_snapshot();
        let outcome = world.upgrade();
        world.assert_outcome(&outcome, OutcomeKind::Refused, Some(code));
        let m = world.m();
        assert!(
            !m.log.iter().any(Call::changes_something),
            "{code}: {:#?}",
            m.log
        );
        drop(m);
        assert_eq!(world.var_snapshot(), before, "{code}");
    };
    for pending in [Pending::Start, Pending::Stop] {
        let world = World::new();
        world.m().pend(pending, None);
        refused(&world, "gcs_state_unsettled");
    }

    let world = World::new();
    world.m().halt(NO_ERROR);
    world.m().remove_service();
    refused(&world, "gcs_not_installed");

    let world = World::new();
    let elsewhere = world.usb.join("Other GCS/simi-gcs.exe");
    world.m().move_image(elsewhere);
    refused(&world, "root_mismatch");
}

/// U18: the check dials the listener the config names, on loopback of its family when it binds
/// every address, always with `Host: 127.0.0.1`.
#[test]
fn the_check_dials_the_configured_listener() {
    let cases: [(Option<&str>, &str, &str); 5] = [
        (None, "127.0.0.1:8000", "127.0.0.1:8000"),
        (
            Some(r#"{"listen":"0.0.0.0"}"#),
            "0.0.0.0:8000",
            "127.0.0.1:8000",
        ),
        (Some(r#"{"listen":"::"}"#), "[::]:8000", "[::1]:8000"),
        (
            Some(r#"{"listen":"192.168.0.5"}"#),
            "192.168.0.5:8000",
            "192.168.0.5:8000",
        ),
        (
            Some(r#"{"hostnames":["gcs-pc"],"tls":false,"http_port":8100}"#),
            "127.0.0.1:8100",
            "127.0.0.1:8100",
        ),
    ];
    for (config, listen, dialed) in cases {
        let world = World::new();
        let path = world.var().join("gcs-config.json");
        match config {
            Some(text) => fs::write(&path, text).unwrap(),
            None => fs::remove_file(&path).unwrap(),
        }
        world.m().listen = listen.parse().unwrap();
        world.m().checks = Box::new(|_| Answer::Fixture("blocked.json"));
        let outcome = world.upgrade();
        world.assert_outcome(&outcome, OutcomeKind::Refused, Some("upgrade_blocked"));
        let m = world.m();
        let requests: Vec<_> = m
            .log
            .iter()
            .filter_map(|call| match call {
                Call::Get { request, .. } => Some(request.clone()),
                _ => None,
            })
            .collect();
        assert!(
            requests.iter().any(|request| request.path == CHECK_PATH),
            "{config:?}: asked"
        );
        for request in requests {
            assert_eq!(request.addr, dialed.parse().unwrap(), "{config:?}");
            assert_eq!(request.host, "127.0.0.1", "{config:?}");
        }
    }

    let world = World::new();
    fs::write(world.var().join("gcs-config.json"), "{not json").unwrap();
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Refused, Some("config_unreadable"));
    let m = world.m();
    assert!(!m.log.iter().any(Call::changes_something));
    assert!(!m.log.iter().any(|call| matches!(call, Call::Get { .. })));
}
