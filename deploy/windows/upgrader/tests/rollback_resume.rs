//! Implementer tests: a rollback resumed after it already started N again must leave N's start
//! type `auto`, as `rolled_back` promises.

#[allow(dead_code)]
mod support;

use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};

use simi_upgrader::host::StartType;
use simi_upgrader::{Command, OutcomeKind, Phase};
use support::*;

fn failing_n1(world: &World) {
    let mut m = world.m();
    m.behaviours.insert(
        N1,
        vec![Behaviour::FailsAfter(std::time::Duration::from_secs(3))],
    );
    m.writes_on_start.push(N1);
}

#[test]
fn a_crash_after_n_started_again_resumes_with_n_on_auto() {
    let recorded = World::new();
    failing_n1(&recorded);
    let mut steps = Vec::new();
    let outcome = recorded.run_hooked(&recorded.upgrade_command(), &mut |step| steps.push(step));
    recorded.assert_back_on_n(&outcome);
    let at = steps
        .iter()
        .rposition(|step| step.phase == Phase::RollingBack)
        .unwrap();

    let world = World::new();
    failing_n1(&world);
    let mut calls = 0;
    let crashed = catch_unwind(AssertUnwindSafe(|| {
        world.run_hooked(&world.upgrade_command(), &mut |_| {
            if calls == at {
                panic_any(Crash);
            }
            calls += 1;
        })
    }));
    assert!(crashed.is_err_and(|panic| panic.is::<Crash>()));
    assert_eq!(world.journal().unwrap()["rollback"], "started");
    assert_eq!(world.m().start_type(), Some(StartType::Auto));

    let outcome = world.run(&Command::Resume);
    world.assert_back_on_n(&outcome);
    world.m().assert_invariants();
}

#[test]
fn a_resume_after_start_previous_stuck_leaves_n_on_auto() {
    let world = World::new();
    failing_n1(&world);
    world.m().behaviours.insert(
        N,
        vec![Behaviour::Healthy, Behaviour::Silent, Behaviour::Healthy],
    );
    let outcome = world.upgrade();
    world.assert_outcome(&outcome, OutcomeKind::Stuck, None);
    assert_eq!(outcome.params["step"], "start_previous");
    assert_eq!(world.journal().unwrap()["rollback"], "started");

    {
        let mut m = world.m();
        m.halt(NO_ERROR);
        m.shell_start();
    }
    let outcome = world.run(&Command::Resume);
    world.assert_back_on_n(&outcome);
    world.m().assert_invariants();
}
