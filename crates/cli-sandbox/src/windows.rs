//! The Job Object every Windows child runs in.

use std::io;

use tokio::process::Child;
use win32job::{ExtendedLimitInfo, Job};

/// `CREATE_NO_WINDOW`: a console child opens no window.
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `BELOW_NORMAL_PRIORITY_CLASS`: the child yields the CPU to normal-priority work.
pub(crate) const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

/// A job holding only `child`, whose only handle the caller owns. Closing it, by drop or by the
/// GCS dying, kills the child.
pub(crate) fn confine(child: &Child) -> io::Result<Job> {
    let handle = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("child already exited"))?;
    let mut limits = ExtendedLimitInfo::new();
    limits.limit_kill_on_job_close();
    let job = Job::create_with_limit_info(&limits).map_err(io::Error::other)?;
    job.assign_process(handle as isize)
        .map_err(io::Error::other)?;
    Ok(job)
}

/// The process's private bytes, or `None` once it cannot be read.
pub(crate) fn private_bytes(handle: isize) -> Option<u64> {
    let counters = win32job::utils::get_process_memory_info(handle).ok()?;
    u64::try_from(counters.private_usage).ok()
}
