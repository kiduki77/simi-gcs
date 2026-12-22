#[test]
fn b_site_fence_upload() {
    assert!(pilot::fence::upload(&ops_api::guard::ArmedGuard));
}
