//! The one way this crate makes an ONNX Runtime session.

use std::path::Path;

use ort::session::Session;

/// A session on the CUDA execution provider, registered with error on failure and
/// `session.disable_cpu_ep_fallback = 1`. There is no CPU constructor.
pub fn cuda_session(model: &Path) -> ort::Result<Session> {
    let _ = model;
    todo!("G6-21: CUDA EP, error on failure, CPU fallback disabled")
}
