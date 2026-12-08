//! Which output tensors an adapter reads, and how many classes they carry.
//! One place, so registration and inference never pick different tensors.

use crate::manifest::Adapter;
use crate::onnx::{Dim, TensorInfo};
use crate::{Rejected, Stage};

fn mismatch() -> Rejected {
    Rejected::new(Stage::Onnx, "adapter_outputs_mismatch")
}

fn fixed(dim: &Dim) -> Option<i64> {
    match dim {
        Dim::Value(n) if *n > 0 => Some(*n),
        _ => None,
    }
}

/// A batch dimension of 1, or one left open.
fn batch_ok(dim: &Dim) -> bool {
    !matches!(dim, Dim::Value(n) if *n != 1)
}

/// RF-DETR: boxes `[1, N, 4]` and class logits `[1, N, C]`, named `dets`
/// and `labels` or told apart by the last dimension. Returns C.
pub fn rfdetr_classes(outputs: &[TensorInfo]) -> Result<i64, Rejected> {
    let rank3: Vec<&TensorInfo> = outputs.iter().filter(|o| o.shape.len() == 3).collect();
    // Python's dict keeps the last tensor of a repeated name.
    let named = |name: &str| rank3.iter().rev().find(|o| o.name == name).copied();
    let (dets, labels) = match (named("dets"), named("labels")) {
        (Some(dets), Some(labels)) => (dets, labels),
        _ => {
            let is_box = |o: &&&TensorInfo| o.shape[2] == Dim::Value(4);
            let boxes: Vec<&&TensorInfo> = rank3.iter().filter(is_box).collect();
            let others: Vec<&&TensorInfo> = rank3.iter().filter(|o| !is_box(o)).collect();
            match (boxes.as_slice(), others.as_slice()) {
                ([dets], [labels]) => (**dets, **labels),
                _ => return Err(mismatch()),
            }
        }
    };
    if dets.shape[2] != Dim::Value(4) || !batch_ok(&dets.shape[0]) || !batch_ok(&labels.shape[0]) {
        return Err(mismatch());
    }
    let classes = fixed(&labels.shape[2]).ok_or_else(mismatch)?;
    if let (Some(a), Some(b)) = (fixed(&dets.shape[1]), fixed(&labels.shape[1]))
        && a != b
    {
        return Err(mismatch());
    }
    Ok(classes)
}

/// YOLOv8: the first output is `[1, 4 + C, N]`. Returns C.
pub fn yolo_classes(outputs: &[TensorInfo]) -> Result<i64, Rejected> {
    let output = outputs
        .first()
        .filter(|o| o.shape.len() == 3)
        .ok_or_else(mismatch)?;
    let channels = fixed(&output.shape[1]).filter(|&c| c >= 5);
    match channels {
        Some(channels) if batch_ok(&output.shape[0]) => Ok(channels - 4),
        _ => Err(mismatch()),
    }
}

/// `adapter_classes`.
pub fn classes(adapter: Adapter, outputs: &[TensorInfo]) -> Result<i64, Rejected> {
    match adapter {
        Adapter::RfdetrV1 => rfdetr_classes(outputs),
        Adapter::YoloV8 => yolo_classes(outputs),
    }
}

/// `guess_output_adapter`: the one adapter whose shape fits, if exactly one
/// does.
pub fn guess(outputs: &[TensorInfo]) -> Option<Adapter> {
    let rfdetr = rfdetr_classes(outputs).is_ok();
    let yolo = yolo_classes(outputs).is_ok_and(|classes| {
        // YOLO has far more candidates (N) than channels (4 + C).
        let n = fixed(&outputs[0].shape[2]);
        outputs.len() == 1 && n.is_none_or(|n| n > classes + 4)
    });
    match (rfdetr, yolo) {
        (true, false) => Some(Adapter::RfdetrV1),
        (false, true) => Some(Adapter::YoloV8),
        _ => None,
    }
}
