//! ONNX inspection in a sandboxed child: the GCS binary's own
//! `inspect-model <path>` subcommand, under `cli-sandbox` limits.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use cli_sandbox::{Failure, Limits, Sandbox};
use model_api::onnx::MAX_ONNX_BYTES;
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

/// Runs inspections in children of `program`.
#[derive(Debug, Clone)]
pub struct SandboxInspector {
    sandbox: Sandbox,
    base_memory: u64,
    memory_per_model_byte: u64,
    wall_time: Duration,
}

impl SandboxInspector {
    /// Memory is 256 MiB plus twice the model's size: the file read whole,
    /// plus the names and shapes taken from it. Two minutes is plenty for a
    /// parse that reads each byte once.
    pub fn new(program: PathBuf) -> SandboxInspector {
        SandboxInspector {
            sandbox: Sandbox::new(program, ALLOWED),
            base_memory: 256 * 1024 * 1024,
            memory_per_model_byte: 2,
            wall_time: Duration::from_secs(120),
        }
    }

    /// The child may use `base_memory + memory_per_model_byte * model size`.
    pub fn with_limits(
        mut self,
        base_memory: u64,
        memory_per_model_byte: u64,
        wall_time: Duration,
    ) -> SandboxInspector {
        self.base_memory = base_memory;
        self.memory_per_model_byte = memory_per_model_byte;
        self.wall_time = wall_time;
        self
    }

    /// The model's inspection, or why the model was refused. A child that
    /// ran out of time or memory, or died, refuses the model too: a model
    /// that takes the parser down is not one to send to a drone.
    pub async fn inspect(&self, model: &Path) -> Result<OnnxInspection, Rejected> {
        let size = tokio::fs::metadata(model)
            .await
            .map_err(|_| refuse("inspection_failed"))?
            .len();
        let limits = Limits {
            memory_bytes: self
                .base_memory
                .saturating_add(size.saturating_mul(self.memory_per_model_byte)),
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
    let report = match std::fs::metadata(model) {
        Ok(meta) if meta.len() > MAX_ONNX_BYTES => ChildReport::Rejected(refuse("not_onnx")),
        Ok(_) => match std::fs::read(model) {
            Ok(data) => match model_api::inspect_onnx(&data) {
                Ok(inspection) => ChildReport::Inspection(inspection),
                Err(rejected) => ChildReport::Rejected(rejected),
            },
            Err(error) if error.kind() == std::io::ErrorKind::OutOfMemory => {
                return ExitCode::from(cli_sandbox::child::EXIT_OUT_OF_MEMORY);
            }
            Err(_) => return ExitCode::from(3),
        },
        Err(_) => return ExitCode::from(3),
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
