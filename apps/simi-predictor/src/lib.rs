//! The OpenFlyScan quality predictor helper (G6-21): the Pi3X backbone, DINO and the head
//! exported to ONNX, run on the CUDA execution provider only. The field GCS starts it once per
//! attempt through `cli-sandbox`; Studio's office analysis (S2-31) reuses it in a Linux
//! container.
//!
//! `simi-predictor --dir <dir> --archive-root <root> --models <models>` reads
//! `<dir>/request.json` ([`capture_quality::PredictorRequest`]), checks every image path, hashes
//! `<models>/{backbone,dino,head}.onnx` against the request's pins, registers CUDA, runs, and
//! writes `<dir>/outcome.json` ([`capture_quality::PredictorOutcome`]). It exits 0 only for `ok`.
//! It writes nothing outside `<dir>`.

pub mod chunks;
pub mod features;
pub mod geometry;
pub mod head;
pub mod helper;
pub mod photo;
pub mod request;
pub mod run;
pub mod session;

pub use capture_quality::{PredictorOutcome, PredictorRequest};
