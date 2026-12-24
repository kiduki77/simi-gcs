//! The product's [`PredictorRunner`]: `simi-predictor` under `cli-sandbox` (G6-21).

use std::path::{Path, PathBuf};

use capture_quality::{PredictorLevel, PredictorOutcome};

use super::{PredictorRunner, PredictorStep, SfmChild, SfmReadError, SfmStartError};

/// `outcome.json` is read up to this many bytes; a longer file is corrupt.
pub const MAX_OUTCOME_BYTES: u64 = 4 << 20;

pub struct HelperPredictorRunner {
    models: PathBuf,
}

impl HelperPredictorRunner {
    /// `models` is `<install>/tools/predictor/models`.
    pub fn new(models: PathBuf) -> HelperPredictorRunner {
        HelperPredictorRunner { models }
    }
}

impl PredictorRunner for HelperPredictorRunner {
    fn levels(&self) -> &[PredictorLevel] {
        todo!("G6-21: the ladder of predictor@1.toml")
    }

    fn start(&self, step: PredictorStep) -> Result<Box<dyn SfmChild>, SfmStartError> {
        let _ = (&self.models, step);
        todo!("G6-21: write request.json and start the helper")
    }

    fn outcome(&self, dir: &Path) -> Result<PredictorOutcome, SfmReadError> {
        let _ = dir;
        todo!("G6-21: read outcome.json under its byte cap")
    }
}
