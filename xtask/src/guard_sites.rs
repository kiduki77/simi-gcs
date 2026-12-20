//! `cargo xtask guard-sites` (G5-30, spec appendix B): every `GuardSite` has a live `b_site_*`
//! test and a call in non-test product code, apart from the sites the exemption lists name.

use std::process::ExitCode;

pub fn run(_args: &[String]) -> ExitCode {
    todo!("G5-30: guard-sites")
}
