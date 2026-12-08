//! What the model list shows of a `.dxmodel` package: its `manifest.json`
//! and `labels.txt`.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

/// The most of either file read.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct DxmodelContents {
    #[schema(value_type = Object)]
    pub manifest: Value,
    pub labels: Vec<String>,
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

pub fn read(path: &Path) -> io::Result<DxmodelContents> {
    let mut archive = zip::ZipArchive::new(File::open(path)?).map_err(invalid)?;
    let mut text = |name: &str| -> io::Result<String> {
        let entry = archive.by_name(name).map_err(invalid)?;
        let mut text = String::new();
        entry.take(MAX_FILE_BYTES).read_to_string(&mut text)?;
        Ok(text.trim_start_matches('\u{feff}').to_owned())
    };
    let manifest = serde_json::from_str(&text("manifest.json")?).map_err(invalid)?;
    let labels = text("labels.txt")?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    Ok(DxmodelContents { manifest, labels })
}
