use ops_api::guard::{ArmedGuard, GuardSite};

#[test]
fn b_site_assistant_card_execute() {
    assert!(ArmedGuard.check(GuardSite::AssistantCardExecute));
}
