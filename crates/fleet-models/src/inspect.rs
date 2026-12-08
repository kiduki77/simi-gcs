//! ONNX inspection in a sandboxed child: the GCS binary's own
//! `inspect-model <path>` subcommand, under `cli-sandbox` limits.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use cli_sandbox::{Failure, Limits, Sandbox};
use model_api::{OnnxInspection, Rejected, Stage};
use serde::{Deserialize, Serialize};

pub const INSPECT_SUBCOMMAND: &str = "inspect-model";
const ALLOWED: &[&str] = &[INSPECT_SUBCOMMAND];

/// What the child prints on stdout, as one JSON value.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChildReport {
    Inspection(OnnxInspection),
    Rejected(Rejected),
}

/// Room for the child process itself on top of what the parser keeps: the
/// binary, its stacks and threads, the allocator. Linux counts all of it as
/// address space.
const PROCESS_OVERHEAD_BYTES: u64 = 256 * 1024 * 1024;

/// Runs inspections in children of `program`.
#[derive(Debug, Clone)]
pub struct SandboxInspector {
    sandbox: Sandbox,
    memory_bytes: u64,
    wall_time: Duration,
}

impl SandboxInspector {
    /// The parser streams the file and keeps at most
    /// [`model_api::INSPECTION_MEMORY_BYTES`], so the cap is fixed whatever
    /// the model's size: 512 MiB a child, with at most
    /// [`crate::CONCURRENT_IMPORTS`] children at once. Two minutes is plenty
    /// for a parse that reads each byte once.
    pub fn new(program: PathBuf) -> SandboxInspector {
        SandboxInspector {
            sandbox: Sandbox::new(program, ALLOWED),
            memory_bytes: model_api::INSPECTION_MEMORY_BYTES + PROCESS_OVERHEAD_BYTES,
            wall_time: Duration::from_secs(120),
        }
    }

    pub fn with_limits(mut self, memory_bytes: u64, wall_time: Duration) -> SandboxInspector {
        self.memory_bytes = memory_bytes;
        self.wall_time = wall_time;
        self
    }

    /// The model's inspection, or why the model was refused. A child that
    /// ran out of time or memory, or died, refuses the model too: a model
    /// that takes the parser down is not one to send to a drone.
    pub async fn inspect(&self, model: &Path) -> Result<OnnxInspection, Rejected> {
        let limits = Limits {
            memory_bytes: self.memory_bytes,
            wall_time: self.wall_time,
            stdout_bytes: 4 * 1024 * 1024,
        };
        let out = self
            .sandbox
            .run(INSPECT_SUBCOMMAND, &[OsString::from(model)], limits)
            .await
            .map_err(|failure| {
                tracing::warn!(%failure, model = %model.display(), "model inspection child failed");
                refuse(match failure {
                    Failure::Timeout => "inspection_timeout",
                    Failure::MemoryLimit => "inspection_memory_limit",
                    Failure::Crashed { .. } | Failure::StdoutTooLarge => "inspection_crashed",
                    Failure::NotAllowed(_) | Failure::Spawn(_) => "inspection_failed",
                })
            })?;
        match serde_json::from_slice(&out) {
            Ok(ChildReport::Inspection(inspection)) => Ok(inspection),
            Ok(ChildReport::Rejected(rejected)) => Err(rejected),
            Err(_) => Err(refuse("inspection_crashed")),
        }
    }
}

fn refuse(reason: &str) -> Rejected {
    Rejected {
        stage: Stage::Onnx,
        reason: reason.to_owned(),
    }
}

/// The child's `main`: waits for the parent's go, inspects, prints one JSON
/// report, exits 0. Anything else is a failure the parent reports.
pub fn child_main(model: &Path) -> ExitCode {
    if cli_sandbox::child::wait_for_go().is_err() {
        return ExitCode::from(2);
    }
    let report = match model_api::inspect_onnx_path(model) {
        Ok(inspection) => ChildReport::Inspection(inspection),
        Err(rejected) => ChildReport::Rejected(rejected),
    };
    let json = serde_json::to_vec(&report).expect("the report serializes");
    let mut stdout = std::io::stdout().lock();
    if stdout
        .write_all(&json)
        .and_then(|()| stdout.flush())
        .is_err()
    {
        return ExitCode::from(4);
    }
    ExitCode::SUCCESS
}
