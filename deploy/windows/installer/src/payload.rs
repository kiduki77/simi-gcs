//! `payload.toml` and the pin texts the server compiles in.

use serde::Deserialize;

use crate::{Archive, ArchiveHash, BuildError, Component, Extract, Payload};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadFile {
    #[serde(default)]
    archive: Vec<ArchiveFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveFile {
    component: String,
    file: String,
    url: String,
    license: String,
    pin: Option<String>,
    sha256: Option<String>,
    version: Option<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    skip: Vec<String>,
    extract: Vec<ExtractFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtractFile {
    from: String,
    to: String,
}

pub(crate) fn parse(text: &str) -> Result<Payload, BuildError> {
    let file: PayloadFile = toml::from_str(text).map_err(|error| BuildError::BadPayload {
        detail: error.message().to_owned(),
    })?;
    let archives = file
        .archive
        .into_iter()
        .map(archive)
        .collect::<Result<_, _>>()?;
    Ok(Payload { archives })
}

fn archive(file: ArchiveFile) -> Result<Archive, BuildError> {
    let bad = |detail: String| BuildError::BadPayload { detail };
    let component = match file.component.as_str() {
        "mediamtx" => Component::Mediamtx,
        "colmap" => Component::Colmap,
        "onnxruntime" => Component::Onnxruntime,
        "cuda" => Component::Cuda,
        "cudnn" => Component::Cudnn,
        other => return Err(bad(format!("{}: unknown component {other}", file.file))),
    };
    let hash = match (file.pin, file.sha256) {
        (Some(name), None) => ArchiveHash::PinLine(name),
        (None, Some(sha256)) if is_sha256(&sha256) => ArchiveHash::Sha256(sha256),
        _ => {
            return Err(bad(format!(
                "{}: give exactly one of pin and sha256 (64 hex digits)",
                file.file
            )));
        }
    };
    if file.extract.is_empty() {
        return Err(bad(format!("{}: nothing to extract", file.file)));
    }
    Ok(Archive {
        component,
        file: file.file,
        extract: file
            .extract
            .into_iter()
            .map(|extract| Extract {
                from: extract.from,
                to: extract.to,
            })
            .collect(),
        exclude: file.exclude,
        skip: file.skip,
        url: file.url,
        license: file.license,
        version: file.version,
        hash,
    })
}

pub(crate) fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `name sha256` lines of a pin file, comment lines included when `comments` is set.
fn pairs(pin: &str, comments: bool) -> impl Iterator<Item = (&str, &str)> {
    pin.lines().filter_map(move |line| {
        let line = match line.strip_prefix('#') {
            Some(rest) if comments => rest,
            Some(_) => return None,
            None if comments => return None,
            None => line,
        };
        let mut words = line.split_whitespace();
        let (name, sha256) = (words.next()?, words.next()?);
        (words.next().is_none() && is_sha256(sha256)).then_some((name, sha256))
    })
}

/// The sha256 an archive comment line pins for `name`.
pub(crate) fn archive_pin<'a>(pin: &'a str, name: &str) -> Option<&'a str> {
    pairs(pin, true).find_map(|(have, sha256)| (have == name).then_some(sha256))
}

/// The sha256 the server pins on the line `name`.
pub(crate) fn line_pin<'a>(pin: &'a str, name: &str) -> Option<&'a str> {
    pairs(pin, false).find_map(|(have, sha256)| (have == name).then_some(sha256))
}

/// The value of the `version` line.
pub(crate) fn version(pin: &str) -> Option<&str> {
    pin.lines()
        .filter_map(|line| line.strip_prefix("version "))
        .map(str::trim)
        .next()
}

/// Every DLL `predictor.version` names: its pinned DLL lines and its `cuda` and `cudnn` lines.
pub(crate) fn predictor_dlls(pin: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in pin.lines().filter(|line| !line.starts_with('#')) {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("cuda" | "cudnn") => names.extend(words.map(str::to_owned)),
            Some(name) if name.to_ascii_lowercase().ends_with(".dll") => {
                names.push(name.to_owned());
            }
            _ => {}
        }
    }
    names
}

#[derive(Deserialize)]
struct ModelTable {
    #[serde(default)]
    models: std::collections::BTreeMap<String, String>,
}

/// The `[models]` table of `predictor@1.toml`: key and sha256.
pub(crate) fn models(text: &str) -> Result<Vec<(String, String)>, BuildError> {
    let table: ModelTable = toml::from_str(text).map_err(|error| BuildError::BadPayload {
        detail: format!("predictor@1.toml: {}", error.message()),
    })?;
    Ok(table.models.into_iter().collect())
}

/// A `skip` pattern. One without `/` matches the file name, one with `/` the whole archive
/// path; `*` stands for any run of characters but `/`.
pub(crate) fn skipped(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|pattern| {
        let subject = if pattern.contains('/') {
            path
        } else {
            path.rsplit('/').next().unwrap_or(path)
        };
        wildcard(pattern.as_bytes(), subject.as_bytes())
    })
}

fn wildcard(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len())
            .take_while(|&skip| !text[..skip].contains(&b'/'))
            .any(|skip| wildcard(rest, &text[skip..])),
        Some((byte, rest)) => text
            .split_first()
            .is_some_and(|(have, text)| have == byte && wildcard(rest, text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_patterns() {
        let patterns = ["bin/*_test.exe".to_owned(), "*.pdb".to_owned()];
        assert!(skipped(&patterns, "bin/sift_test.exe"));
        assert!(skipped(&patterns, "plugins/platforms/qwindows.pdb"));
        assert!(!skipped(&patterns, "bin/colmap.exe"));
        assert!(!skipped(&patterns, "bin/sub/x_test.exe"));
    }

    #[test]
    fn pin_lines() {
        let pin = "# a.zip 0000000000000000000000000000000000000000000000000000000000000001\n\
                   version 1.0\n\
                   cpu 0000000000000000000000000000000000000000000000000000000000000002\n";
        assert_eq!(
            archive_pin(pin, "a.zip"),
            Some("0000000000000000000000000000000000000000000000000000000000000001")
        );
        assert_eq!(line_pin(pin, "a.zip"), None);
        assert_eq!(
            line_pin(pin, "cpu"),
            Some("0000000000000000000000000000000000000000000000000000000000000002")
        );
        assert_eq!(version(pin), Some("1.0"));
    }
}
