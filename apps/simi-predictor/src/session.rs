//! The one way this crate makes an ONNX Runtime session.
//!
//! ONNX Runtime is loaded at run time: `ORT_DYLIB_PATH` when it is set, else the library beside
//! the executable (`<install>/tools/predictor/`). Every session runs on the CUDA execution
//! provider alone, with every symbolic dimension fixed so that no shape node needs the CPU.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ort::environment::Environment;
use ort::ep::{self, ArenaExtendStrategy, ExecutionProvider as _};
use ort::session::Session;

#[cfg(windows)]
const LIBRARY: &str = "onnxruntime.dll";
#[cfg(not(windows))]
const LIBRARY: &str = "libonnxruntime.so";

static ENVIRONMENT: OnceLock<Result<Environment, String>> = OnceLock::new();

/// The ONNX Runtime library this process loads, when there is one.
fn library() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ORT_DYLIB_PATH") {
        return Some(PathBuf::from(path));
    }
    let beside = std::env::current_exe().ok()?.parent()?.join(LIBRARY);
    beside.is_file().then_some(beside)
}

/// The process's ONNX Runtime environment, loading the library the first time.
pub fn environment() -> Result<&'static Environment, String> {
    ENVIRONMENT
        .get_or_init(|| {
            let path = library().ok_or_else(|| format!("no {LIBRARY}"))?;
            if !path.is_file() {
                return Err(format!("{}: not a file", path.display()));
            }
            let loaded = std::panic::catch_unwind(|| {
                ort::init_from(&path)
                    .map_err(|error| error.to_string())?
                    .with_name("simi-predictor")
                    .build()
                    .map_err(|error| error.to_string())
            });
            loaded.unwrap_or_else(|_| Err(format!("{}: did not load", path.display())))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// A one-node graph (`export/probe.py`).
const PROBE: &[u8] = include_bytes!("probe.onnx");

/// Whether a CUDA device runs a graph here: the execution provider is in the loaded library and
/// a session on it alone loads. `Err` names why not.
pub fn cuda_device() -> Result<(), String> {
    let environment = environment()?;
    if !ep::CUDA::is_available().unwrap_or(false) {
        return Err("the CUDA execution provider is not in this ONNX Runtime".to_owned());
    }
    Session::builder(environment)
        .and_then(|builder| {
            builder
                .with_execution_providers([ep::CUDA::default().build().error_on_failure()])?
                .with_config_entry("session.disable_cpu_ep_fallback", "1")
                .map_err(Into::into)
        })
        .and_then(|mut builder| builder.commit_from_memory(PROBE))
        .map(drop)
        .map_err(|error| error.to_string())
}

/// What a session is made with besides its model and dimensions.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// The CUDA arena's limit, bytes.
    pub memory_limit: Option<usize>,
}

/// A session on the CUDA execution provider, registered with error on failure and
/// `session.disable_cpu_ep_fallback = 1`, with one free-dimension override per entry of `dims`.
/// There is no CPU constructor.
pub fn cuda_session(model: &Path, dims: &[(&str, i64)]) -> ort::Result<Session> {
    cuda_session_with(model, dims, Options::default())
}

/// [`cuda_session`] with `options`.
pub fn cuda_session_with(
    model: &Path,
    dims: &[(&str, i64)],
    options: Options,
) -> ort::Result<Session> {
    let environment = environment().map_err(ort::Error::new)?;
    let mut cuda = ep::CUDA::default()
        .with_arena_extend_strategy(ArenaExtendStrategy::SameAsRequested)
        .with_conv_max_workspace(false);
    if let Some(limit) = options.memory_limit {
        cuda = cuda.with_memory_limit(limit);
    }
    let mut builder = Session::builder(environment)?
        .with_execution_providers([cuda.build().error_on_failure()])?
        .with_config_entry("session.disable_cpu_ep_fallback", "1")?;
    for (name, size) in dims {
        builder = builder.with_dimension_override(name, *size)?;
    }
    builder.commit_from_file(model)
}
