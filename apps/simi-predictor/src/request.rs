//! What the helper checks before any CUDA call: the request's shape and version, every image
//! path, and every model file against its pin.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use capture_quality::{ModelPins, PREDICTOR_WIRE_VERSION, PredictorRequest};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The request, or why it is refused with the attempt it names, when it names one.
pub fn parse(bytes: &[u8]) -> Result<PredictorRequest, (u32, String)> {
    let attempt = serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|value| value.get("attempt")?.as_u64())
        .and_then(|attempt| u32::try_from(attempt).ok())
        .unwrap_or(0);
    let request: PredictorRequest =
        serde_json::from_slice(bytes).map_err(|error| (attempt, error.to_string()))?;
    if request.version != PREDICTOR_WIRE_VERSION {
        return Err((attempt, format!("version {}", request.version)));
    }
    Ok(request)
}

/// `path` under `root`, when it is relative and stays below `root`: no root, drive or UNC prefix,
/// no empty, `.` or `..` component, either separator.
pub fn under(root: &Path, path: &str) -> Option<PathBuf> {
    if path.is_empty() || path.starts_with(['/', '\\']) {
        return None;
    }
    let mut joined = root.to_path_buf();
    for part in path.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." || part.contains(':') {
            return None;
        }
        joined.push(part);
    }
    Some(joined)
}

/// Every image of `request` under `root`, or the first path refused.
pub fn images(root: &Path, request: &PredictorRequest) -> Result<Vec<PathBuf>, String> {
    request
        .images
        .iter()
        .map(|image| under(root, &image.path).ok_or_else(|| format!("image path {:?}", image.path)))
        .collect()
}

/// The three model files in the order the pins name them.
pub fn models(dir: &Path, pins: &ModelPins) -> [(&'static str, PathBuf, String); 3] {
    [
        ("backbone.onnx", &pins.backbone),
        ("dino.onnx", &pins.dino),
        ("head.onnx", &pins.head),
    ]
    .map(|(name, pin)| (name, dir.join(name), pin.to_ascii_lowercase()))
}

/// The first model whose file is missing or whose sha256 is not its pin.
pub fn mismatched(dir: &Path, pins: &ModelPins) -> Option<&'static str> {
    models(dir, pins)
        .into_iter()
        .find(|(_, path, pin)| sha256(path).as_deref() != Some(pin.as_str()))
        .map(|(name, _, _)| name)
}

fn sha256(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut block = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut block).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&block[..read]);
    }
    Some(
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_paths_stay_under_the_root() {
        let root = Path::new("archive");
        assert_eq!(
            under(root, "3-1/3-x/g1/photos/0001.jpg"),
            Some(
                root.join("3-1")
                    .join("3-x")
                    .join("g1")
                    .join("photos")
                    .join("0001.jpg")
            )
        );
        for refused in [
            "",
            "/etc/passwd",
            "\\\\server\\share\\a.jpg",
            "C:/Windows/win.ini",
            "C:Windows",
            "a/../b",
            "a/./b",
            "a//b",
            "a/b/..",
        ] {
            assert_eq!(under(root, refused), None, "{refused}");
        }
    }

    #[test]
    fn a_refused_request_keeps_its_attempt() {
        assert_eq!(parse(b"{\"attempt\":9,\"extra\":1}").unwrap_err().0, 9);
        assert_eq!(parse(b"not json").unwrap_err().0, 0);
    }
}
