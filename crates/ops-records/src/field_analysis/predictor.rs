//! The product's [`PredictorRunner`]: `simi-predictor` under `cli-sandbox` (G6-21), and what the
//! analyser makes of the outcome a run left.
//!
//! The helper is `<install>/tools/predictor/simi-predictor.exe`, its models
//! `<install>/tools/predictor/models/`. Each start writes `<dir>/request.json` and runs
//! `simi-predictor --dir <dir> --archive-root <root> --models <models>`; the helper writes
//! `<dir>/outcome.json`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use capture_quality::{
    CellPrediction, PREDICTOR_WIRE_VERSION, PredictorLevel, PredictorOutcome, PredictorParams,
    PredictorRequest, PredictorResult,
};
use cli_sandbox::{AllowedCommand, Allowlist, Arg, Executable, Exit, Priority, Sandboxed};
use simi_http::BoxFuture;
use world_api::reshoot::GeoPoint;

use super::{
    AnalysisNote, PredictorRunner, PredictorStep, SfmChild, SfmReadError, SfmStartError, StepExit,
};

/// `outcome.json` is read up to this many bytes; a longer file is corrupt.
pub const MAX_OUTCOME_BYTES: u64 = 4 << 20;
pub(super) const REQUEST: &str = "request.json";
pub(super) const OUTCOME: &str = "outcome.json";
const COMMAND: &str = "simi-predictor";
#[cfg(windows)]
const EXECUTABLE: &str = "simi-predictor.exe";
#[cfg(not(windows))]
const EXECUTABLE: &str = "simi-predictor";

pub struct HelperPredictorRunner {
    models: PathBuf,
}

impl HelperPredictorRunner {
    /// `models` is `<install>/tools/predictor/models`.
    pub fn new(models: PathBuf) -> HelperPredictorRunner {
        HelperPredictorRunner { models }
    }

    /// Whether the helper and its three models are installed.
    pub fn installed(&self) -> bool {
        self.executable().is_file()
            && ["backbone.onnx", "dino.onnx", "head.onnx"]
                .iter()
                .all(|name| self.models.join(name).is_file())
    }
}

impl PredictorRunner for HelperPredictorRunner {
    fn levels(&self) -> &[PredictorLevel] {
        &PredictorParams::v1().levels
    }

    fn executable(&self) -> PathBuf {
        match self.models.parent() {
            Some(dir) => dir.join(EXECUTABLE),
            None => PathBuf::from(EXECUTABLE),
        }
    }

    fn start(&self, step: PredictorStep) -> Result<Box<dyn SfmChild>, SfmStartError> {
        let executable =
            Executable::new(step.executable.clone()).ok_or(SfmStartError::NotAllowed)?;
        let text = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or(SfmStartError::NotAllowed)
        };
        let (dir, root, models) = (
            text(&step.dir)?,
            text(&step.archive_root)?,
            text(&self.models)?,
        );
        std::fs::create_dir_all(&step.dir).map_err(SfmStartError::Start)?;
        let request = serde_json::to_vec(&step.request)
            .map_err(|error| SfmStartError::Start(std::io::Error::other(error)))?;
        std::fs::write(step.dir.join(REQUEST), request).map_err(SfmStartError::Start)?;
        let literal = |text: &str| Arg::Literal(text.to_owned());
        let command = AllowedCommand {
            name: COMMAND,
            executable,
            args: vec![
                literal("--dir"),
                literal(&dir),
                literal("--archive-root"),
                literal(&root),
                literal("--models"),
                literal(&models),
            ],
        };
        let args =
            ["--dir", &dir, "--archive-root", &root, "--models", &models].map(OsString::from);
        match Allowlist::new(vec![command]).spawn_at(COMMAND, &args, step.limits, Priority::Normal)
        {
            Ok(child) => Ok(Box::new(HelperChild(child))),
            Err(
                cli_sandbox::SpawnError::Start(error) | cli_sandbox::SpawnError::Confine(error),
            ) => Err(SfmStartError::Start(error)),
            Err(_) => Err(SfmStartError::NotAllowed),
        }
    }

    fn outcome(&self, dir: &Path) -> Result<PredictorOutcome, SfmReadError> {
        let file = match std::fs::File::open(dir.join(OUTCOME)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SfmReadError::Missing);
            }
            Err(error) => return Err(SfmReadError::Corrupt(error.to_string())),
        };
        let mut bytes = Vec::new();
        file.take(MAX_OUTCOME_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| SfmReadError::Corrupt(error.to_string()))?;
        if bytes.len() as u64 > MAX_OUTCOME_BYTES {
            return Err(SfmReadError::Corrupt(format!(
                "over {MAX_OUTCOME_BYTES} bytes"
            )));
        }
        serde_json::from_slice(&bytes).map_err(|error| SfmReadError::Corrupt(error.to_string()))
    }
}

struct HelperChild(Sandboxed);

impl SfmChild for HelperChild {
    fn id(&self) -> Option<u32> {
        self.0.id()
    }

    fn wait(&mut self) -> BoxFuture<'_, StepExit> {
        Box::pin(async move {
            match self.0.wait().await {
                Ok(Exit::Exited(status)) if status.success() => StepExit::Success,
                Ok(Exit::Exited(status)) => StepExit::Failed {
                    code: status.code(),
                },
                Ok(Exit::TimedOut) => StepExit::TimedOut,
                Ok(Exit::OverMemory) => StepExit::OverMemory,
                Err(_) => StepExit::Failed { code: None },
            }
        })
    }

    fn kill(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.0.kill().await;
        })
    }
}

/// What one helper run ended with, for the analyser.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Answer {
    /// Every region with a number, as a cell prediction.
    Scores {
        predictions: Vec<CellPrediction>,
        peak_vram_bytes: Option<u64>,
    },
    /// Out of GPU memory at this rung: the next one may fit.
    OutOfMemory,
    /// The run is over with this note.
    Over(AnalysisNote),
}

/// The answer of a run that exited with `exit` and left `outcome` for `request`. Only an `ok`
/// outcome of this attempt at this level, after a clean exit, naming each requested region once
/// with a finite non-negative error or `null`, gives scores.
pub(super) fn answer(
    request: &PredictorRequest,
    exit: StepExit,
    outcome: Result<PredictorOutcome, SfmReadError>,
) -> Answer {
    let exited_ok = match exit {
        StepExit::Success => true,
        StepExit::Failed { .. } => false,
        StepExit::TimedOut => return Answer::Over(AnalysisNote::PredictorTimedOut),
        StepExit::OverMemory => return Answer::Over(AnalysisNote::PredictorOverMemory),
    };
    let failed = Answer::Over(AnalysisNote::PredictorFailed);
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(?error, "predictor outcome unreadable");
            return failed;
        }
    };
    if outcome.version != PREDICTOR_WIRE_VERSION || outcome.attempt != request.attempt {
        return failed;
    }
    let (level, regions, peak_vram_bytes) = match outcome.result {
        PredictorResult::Ok {
            level,
            regions,
            peak_vram_bytes,
        } if exited_ok => (level, regions, peak_vram_bytes),
        PredictorResult::Ok { .. } => return failed,
        PredictorResult::NoCuda => return Answer::Over(AnalysisNote::PredictorUnavailable),
        PredictorResult::OutOfMemory => return Answer::OutOfMemory,
        PredictorResult::ModelMismatch { file } => {
            tracing::warn!(%file, "predictor model is not the pinned one");
            return Answer::Over(AnalysisNote::PredictorModelMismatch);
        }
        PredictorResult::BadRequest { detail } | PredictorResult::Failed { detail } => {
            tracing::warn!(%detail, "predictor failed");
            return failed;
        }
    };
    if level != request.level || regions.len() != request.regions.len() {
        return failed;
    }
    let mut places: HashMap<u32, GeoPoint> = request
        .regions
        .iter()
        .map(|region| (region.id, region.at))
        .collect();
    let map = PredictorParams::v1().score_map;
    let mut predictions = Vec::new();
    for region in regions {
        let Some(at) = places.remove(&region.id) else {
            return failed;
        };
        match region.error {
            Some(error) if error.is_finite() && error >= 0.0 => predictions.push(CellPrediction {
                at,
                score: ((map.e_bad - error) / (map.e_bad - map.e_good)).clamp(0.0, 1.0),
            }),
            Some(_) => return failed,
            None => {}
        }
    }
    if predictions.is_empty() {
        return Answer::Over(AnalysisNote::PredictorNoScores);
    }
    Answer::Scores {
        predictions,
        peak_vram_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use capture_quality::{ModelPins, RegionError, RequestRegion};

    fn request() -> PredictorRequest {
        let pins = "0".repeat(64);
        PredictorRequest {
            version: 1,
            attempt: 2,
            models: ModelPins {
                backbone: pins.clone(),
                dino: pins.clone(),
                head: pins,
            },
            level: PredictorParams::v1().levels[0],
            images: Vec::new(),
            regions: (0..3)
                .map(|id| RequestRegion {
                    id,
                    at: GeoPoint {
                        lat: 37.0,
                        lon: 127.0 + f64::from(id) * 1e-4,
                    },
                    ground_h_ellipsoid_m: 50.0,
                    size_m: 5.0,
                })
                .collect(),
        }
    }

    fn ok(request: &PredictorRequest, errors: [Option<f64>; 3]) -> PredictorOutcome {
        PredictorOutcome {
            version: 1,
            attempt: request.attempt,
            result: PredictorResult::Ok {
                level: request.level,
                regions: errors
                    .iter()
                    .enumerate()
                    .map(|(id, error)| RegionError {
                        id: id as u32,
                        error: *error,
                    })
                    .collect(),
                peak_vram_bytes: Some(7),
            },
        }
    }

    #[test]
    fn an_ok_outcome_after_a_failed_exit_is_not_blended() {
        let request = request();
        let outcome = ok(&request, [Some(0.0), None, Some(1.0)]);
        let answer = super::answer(&request, StepExit::Failed { code: Some(1) }, Ok(outcome));
        assert_eq!(answer, Answer::Over(AnalysisNote::PredictorFailed));
    }

    #[test]
    fn scores_map_through_the_table() {
        let request = request();
        let outcome = ok(&request, [Some(0.0), None, Some(0.25)]);
        let Answer::Scores {
            predictions,
            peak_vram_bytes,
        } = super::answer(&request, StepExit::Success, Ok(outcome))
        else {
            panic!("scores");
        };
        assert_eq!(peak_vram_bytes, Some(7));
        let map = PredictorParams::v1().score_map;
        let want = |e: f64| ((map.e_bad - e) / (map.e_bad - map.e_good)).clamp(0.0, 1.0);
        assert_eq!(predictions.len(), 2, "null gives none");
        assert_eq!(predictions[0].at, request.regions[0].at);
        assert_eq!(predictions[0].score, want(0.0));
        assert_eq!(predictions[1].at, request.regions[2].at);
        assert_eq!(predictions[1].score, want(0.25));
    }

    #[test]
    fn the_runner_names_the_helper_beside_its_models() {
        let runner = HelperPredictorRunner::new(PathBuf::from("/install/tools/predictor/models"));
        assert_eq!(
            runner.executable(),
            Path::new("/install/tools/predictor").join(EXECUTABLE)
        );
        assert!(!runner.installed());
    }
}
