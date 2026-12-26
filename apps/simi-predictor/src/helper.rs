//! The helper's one run: request in, outcome out.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use capture_quality::{PREDICTOR_WIRE_VERSION, PredictorOutcome, PredictorResult};

use crate::request;
use crate::run::{self, RunError};
use crate::session;

/// `--dir <dir> --archive-root <root> --models <models>`, each once, in any order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub dir: PathBuf,
    pub archive_root: PathBuf,
    pub models: PathBuf,
}

impl Args {
    pub fn parse(args: &[OsString]) -> Option<Args> {
        let (mut dir, mut root, mut models) = (None, None, None);
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let slot = match flag.to_str()? {
                "--dir" => &mut dir,
                "--archive-root" => &mut root,
                "--models" => &mut models,
                _ => return None,
            };
            if slot.replace(PathBuf::from(it.next()?)).is_some() {
                return None;
            }
        }
        Some(Args {
            dir: dir?,
            archive_root: root?,
            models: models?,
        })
    }
}

/// The result of a run on `args`, and the attempt it answers.
pub fn answer(args: &Args) -> (u32, PredictorResult) {
    let bytes = match std::fs::read(args.dir.join("request.json")) {
        Ok(bytes) => bytes,
        Err(error) => {
            return (
                0,
                PredictorResult::BadRequest {
                    detail: format!("request.json: {error}"),
                },
            );
        }
    };
    let request = match request::parse(&bytes) {
        Ok(request) => request,
        Err((attempt, detail)) => return (attempt, PredictorResult::BadRequest { detail }),
    };
    let attempt = request.attempt;
    let images = match request::images(&args.archive_root, &request) {
        Ok(images) => images,
        Err(detail) => return (attempt, PredictorResult::BadRequest { detail }),
    };
    if let Some(file) = request::mismatched(&args.models, &request.models) {
        return (
            attempt,
            PredictorResult::ModelMismatch {
                file: file.to_owned(),
            },
        );
    }
    if let Err(detail) = session::cuda_device() {
        eprintln!("no CUDA: {detail}");
        return (attempt, PredictorResult::NoCuda);
    }
    let result = match run::run(&request, &images, &args.models) {
        Ok(regions) => PredictorResult::Ok {
            level: request.level,
            regions,
            peak_vram_bytes: None,
        },
        Err(RunError::OutOfMemory) => PredictorResult::OutOfMemory,
        Err(RunError::Failed(detail)) => PredictorResult::Failed { detail },
    };
    (attempt, result)
}

/// Runs, writes `<dir>/outcome.json` through a temporary file in `<dir>`, and exits 0 only for
/// `ok`.
pub fn main(args: &Args) -> ExitCode {
    let (attempt, result) = answer(args);
    let ok = matches!(result, PredictorResult::Ok { .. });
    let outcome = PredictorOutcome {
        version: PREDICTOR_WIRE_VERSION,
        attempt,
        result,
    };
    match write(&args.dir, &outcome) {
        Ok(()) if ok => ExitCode::SUCCESS,
        Ok(()) => ExitCode::from(1),
        Err(error) => {
            eprintln!("outcome.json: {error}");
            ExitCode::from(3)
        }
    }
}

fn write(dir: &Path, outcome: &PredictorOutcome) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(outcome).map_err(std::io::Error::other)?;
    let temporary = dir.join(".outcome.json.part");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, dir.join("outcome.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_the_three_flags_once() {
        let args = |list: &[&str]| -> Vec<OsString> { list.iter().map(OsString::from).collect() };
        let parsed = Args::parse(&args(&[
            "--models",
            "m",
            "--dir",
            "d",
            "--archive-root",
            "r",
        ]));
        assert_eq!(
            parsed,
            Some(Args {
                dir: "d".into(),
                archive_root: "r".into(),
                models: "m".into(),
            })
        );
        assert_eq!(Args::parse(&args(&["--dir", "d", "--dir", "e"])), None);
        assert_eq!(Args::parse(&args(&["--dir", "d", "--models", "m"])), None);
        assert_eq!(Args::parse(&args(&["--cpu"])), None);
    }
}
