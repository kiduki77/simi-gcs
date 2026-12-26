use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use simi_installer::{BuildError, Inputs, Payload, Pins, Profile, Signing, sha256_file};

const USAGE: &str = "usage: simi-installer fetch --cache <dir>
       simi-installer build --profile release|ci --version X.Y.Z --bins <dir> --web <dir>
                            --cache <dir> --vc-redist <dir> [--models <dir>]
                            [--sign <thumbprint> [--timestamp <url>]] --out <dir>

fetch  Downloads every archive of payload.toml into <dir> with curl.exe and checks its
       sha256. An archive already there with the right sha256 is kept.
build  Stages the install tree, writes release_manifest.json, signs our binaries and
       builds simi-gcs-<version>-x64/ (the MSI, its cabs and the manifest) under --out.
       Works offline. A release build needs --models, --sign and --timestamp.";

/// License texts no archive carries, by staged path.
const LICENSES: &[(&str, &str)] = &[(
    "licenses/colmap/LICENSE.txt",
    include_str!("../licenses/colmap.txt"),
)];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.split_first() {
        Some((command, rest)) if command == "fetch" => {
            options(rest).and_then(|options| fetch(&options))
        }
        Some((command, rest)) if command == "build" => {
            options(rest).and_then(|options| build(&options))
        }
        _ => Err(Usage::Bad),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Usage::Bad) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(Usage::Failed(error)) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

enum Usage {
    Bad,
    Failed(BuildError),
}

impl From<BuildError> for Usage {
    fn from(error: BuildError) -> Usage {
        Usage::Failed(error)
    }
}

type Options = Vec<(String, String)>;

/// `--name value` pairs; a name may appear once.
fn options(args: &[String]) -> Result<Options, Usage> {
    let mut options: Options = Vec::new();
    for pair in args.chunks(2) {
        match pair {
            [name, value] if name.starts_with("--") => {
                let name = name.trim_start_matches("--").to_owned();
                if options.iter().any(|(have, _)| *have == name) {
                    return Err(Usage::Bad);
                }
                options.push((name, value.clone()));
            }
            _ => return Err(Usage::Bad),
        }
    }
    Ok(options)
}

fn get<'a>(options: &'a Options, name: &str) -> Option<&'a str> {
    options
        .iter()
        .find_map(|(have, value)| (have == name).then_some(value.as_str()))
}

fn need<'a>(options: &'a Options, name: &str) -> Result<&'a str, Usage> {
    get(options, name).ok_or(Usage::Bad)
}

fn only(options: &Options, allowed: &[&str]) -> Result<(), Usage> {
    if options
        .iter()
        .all(|(name, _)| allowed.contains(&name.as_str()))
    {
        Ok(())
    } else {
        Err(Usage::Bad)
    }
}

fn fetch(options: &Options) -> Result<(), Usage> {
    only(options, &["cache"])?;
    let cache = PathBuf::from(need(options, "cache")?);
    std::fs::create_dir_all(&cache).map_err(|error| io(&cache, &error))?;
    let payload = Payload::shipped()?;
    let pins = Pins::shipped();
    for archive in &payload.archives {
        let expected = Payload::expected_sha256(archive, &pins).ok_or_else(|| {
            BuildError::ArchiveMismatch {
                file: archive.file.clone(),
            }
        })?;
        let path = cache.join(&archive.file);
        if path.is_file() && sha256_file(&path)? == expected {
            eprintln!("{}: cached", archive.file);
            continue;
        }
        let partial = cache.join(format!("{}.partial", archive.file));
        eprintln!("{}: downloading {}", archive.file, archive.url);
        let status = Command::new(curl())
            .args([
                "--location",
                "--fail",
                "--silent",
                "--show-error",
                "--retry",
                "3",
            ])
            .arg("--output")
            .arg(&partial)
            .arg(&archive.url)
            .status()
            .map_err(|error| BuildError::ToolFailed {
                tool: "curl".to_owned(),
                detail: error.to_string(),
            })?;
        if !status.success() {
            return Err(BuildError::ToolFailed {
                tool: "curl".to_owned(),
                detail: format!("{status} for {}", archive.url),
            }
            .into());
        }
        if sha256_file(&partial)? != expected {
            let _ = std::fs::remove_file(&partial);
            return Err(BuildError::ArchiveMismatch {
                file: archive.file.clone(),
            }
            .into());
        }
        std::fs::rename(&partial, &path).map_err(|error| io(&path, &error))?;
    }
    Ok(())
}

fn curl() -> &'static str {
    if cfg!(windows) { "curl.exe" } else { "curl" }
}

fn build(options: &Options) -> Result<(), Usage> {
    only(
        options,
        &[
            "profile",
            "version",
            "bins",
            "web",
            "cache",
            "vc-redist",
            "models",
            "sign",
            "timestamp",
            "out",
        ],
    )?;
    let profile = match need(options, "profile")? {
        "release" => Profile::Release,
        "ci" => Profile::Ci,
        _ => return Err(Usage::Bad),
    };
    let path = |name: &str| need(options, name).map(PathBuf::from);
    let inputs = Inputs {
        profile,
        version: need(options, "version")?.to_owned(),
        bins: path("bins")?,
        web: path("web")?,
        cache: path("cache")?,
        vc_redist: path("vc-redist")?,
        models: get(options, "models").map(PathBuf::from),
        out: path("out")?,
        pins: Pins::shipped(),
        payload: Payload::shipped()?,
        build_sha: build_sha(),
        extra: LICENSES
            .iter()
            .map(|(path, text)| ((*path).to_owned(), text.as_bytes().to_vec()))
            .collect(),
    };
    let signing = match (get(options, "sign"), get(options, "timestamp")) {
        (Some(thumbprint), timestamp) => Some(Signing {
            thumbprint: thumbprint.to_owned(),
            timestamp_url: timestamp.map(str::to_owned),
        }),
        (None, None) => None,
        (None, Some(_)) => return Err(Usage::Bad),
    };
    let release = simi_installer::build(&inputs, signing.as_ref())?;
    println!("{}", release.dir.display());
    Ok(())
}

/// `GITHUB_SHA`, else the checkout's `HEAD`, else empty.
fn build_sha() -> String {
    if let Ok(sha) = std::env::var("GITHUB_SHA") {
        return sha;
    }
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .unwrap_or_default()
}

fn io(path: &Path, error: &std::io::Error) -> BuildError {
    BuildError::Io {
        path: path.display().to_string(),
        detail: error.to_string(),
    }
}
