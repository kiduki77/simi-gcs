//! The install tree: every file the MSI installs, checked before it is written and again on
//! disk, with `release_manifest.json` at its root.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    Archive, BuildError, Component, Inputs, Payload, Profile, Staged, check_version, payload, pe,
};

pub(crate) const MANIFEST: &str = "release_manifest.json";
/// A CAB holds files under 2 GiB.
const MAX_FILE_BYTES: u64 = (1 << 31) - 1;
/// Our binaries, by input name and staged path. Only these are ever signed.
pub(crate) const OURS: [(&str, &str); 3] = [
    ("simi-gcs.exe", "simi-gcs.exe"),
    ("simi-gcs-shell.exe", "simi-gcs-shell.exe"),
    ("simi-predictor.exe", "tools/predictor/simi-predictor.exe"),
];
const WEB: &str = "web/apps/gcs/dist/";
const MODELS: &str = "tools/predictor/models/";
/// The roots of the tools whose DLLs a program of the same root loads.
const TOOL_ROOTS: [&str; 4] = [
    "tools/colmap/cuda/",
    "tools/colmap/cpu/",
    "tools/predictor/",
    "mediamtx/",
];
/// Where the CUDA driver DLL may be imported: it comes with the NVIDIA driver, not the MSI.
const CUDA_ROOTS: [&str; 2] = ["tools/colmap/cuda/", "tools/predictor/"];
/// DLLs every Windows 11 x64 installation has in `System32`.
const SYSTEM_DLLS: &[&str] = &[
    "advapi32.dll",
    "authz.dll",
    "bcrypt.dll",
    "bcryptprimitives.dll",
    "cfgmgr32.dll",
    "combase.dll",
    "comctl32.dll",
    "comdlg32.dll",
    "crypt32.dll",
    "d2d1.dll",
    "d3d11.dll",
    "d3d12.dll",
    "d3d9.dll",
    "dbghelp.dll",
    "dcomp.dll",
    "dnsapi.dll",
    "dwmapi.dll",
    "dwrite.dll",
    "dxgi.dll",
    "gdi32.dll",
    "gdiplus.dll",
    "glu32.dll",
    "hid.dll",
    "imm32.dll",
    "iphlpapi.dll",
    "kernel32.dll",
    "kernelbase.dll",
    "mpr.dll",
    "msimg32.dll",
    "msvcrt.dll",
    "ncrypt.dll",
    "netapi32.dll",
    "normaliz.dll",
    "ntdll.dll",
    "ole32.dll",
    "oleacc.dll",
    "oleaut32.dll",
    "opengl32.dll",
    "pdh.dll",
    "powrprof.dll",
    "propsys.dll",
    "psapi.dll",
    "rpcrt4.dll",
    "secur32.dll",
    "setupapi.dll",
    "shcore.dll",
    "shell32.dll",
    "shlwapi.dll",
    "synchronization.dll",
    "ucrtbase.dll",
    "uiautomationcore.dll",
    "user32.dll",
    "userenv.dll",
    "usp10.dll",
    "uxtheme.dll",
    "version.dll",
    "winhttp.dll",
    "wininet.dll",
    "winmm.dll",
    "winspool.drv",
    "wintrust.dll",
    "wldap32.dll",
    "ws2_32.dll",
    "wtsapi32.dll",
];

/// One file of the tree, before it is written.
enum Source {
    Entry { archive: usize, name: String },
    File(PathBuf),
    Bytes(Vec<u8>),
}

/// Stages the tree under `inputs.out`, unsigned.
pub fn stage(inputs: &Inputs) -> Result<Staged, BuildError> {
    check_version(&inputs.version)?;
    let models = models(inputs)?;
    verify_archives(inputs)?;
    let plan = plan(inputs, &models)?;

    fs::create_dir_all(&inputs.out).map_err(|error| BuildError::io(&inputs.out, error))?;
    let staging = inputs.out.join(".staging");
    let tree = inputs.out.join("tree");
    remove_dir(&staging)?;
    let written =
        write(inputs, &plan, &staging).and_then(|()| finish(inputs, &staging, models.is_some()));
    if let Err(error) = written {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    remove_dir(&tree)?;
    fs::rename(&staging, &tree).map_err(|error| BuildError::io(&tree, error))?;
    Ok(Staged { tree })
}

fn remove_dir(dir: &Path) -> Result<(), BuildError> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(BuildError::io(dir, error)),
        _ => Ok(()),
    }
}

/// The models of a `release` build, by staged name, checked against `[models]`.
fn models(inputs: &Inputs) -> Result<Option<Vec<(String, PathBuf)>>, BuildError> {
    if inputs.profile == Profile::Ci {
        return Ok(None);
    }
    let dir = inputs.models.as_ref().ok_or(BuildError::ModelsMissing)?;
    let mut models = Vec::new();
    for (key, pinned) in payload::models(&inputs.pins.models)? {
        let file = format!("{key}.onnx");
        let path = dir.join(&file);
        if !path.is_file() {
            return Err(BuildError::ModelsMissing);
        }
        if sha256_file(&path)? != pinned.to_ascii_lowercase() {
            return Err(BuildError::ModelMismatch { file });
        }
        models.push((file, path));
    }
    if models.is_empty() {
        return Err(BuildError::ModelsMissing);
    }
    Ok(Some(models))
}

fn verify_archives(inputs: &Inputs) -> Result<(), BuildError> {
    for archive in &inputs.payload.archives {
        let path = inputs.cache.join(&archive.file);
        if !path.is_file() {
            return Err(BuildError::ArchiveMissing {
                file: archive.file.clone(),
            });
        }
        let expected = Payload::expected_sha256(archive, &inputs.pins);
        if expected.map(str::to_ascii_lowercase) != Some(sha256_file(&path)?) {
            return Err(BuildError::ArchiveMismatch {
                file: archive.file.clone(),
            });
        }
    }
    Ok(())
}

/// Every staged path and its source, each refused before anything is written when it would
/// land outside the tree, in operator data, or in Python, or be too large for a CAB.
fn plan(
    inputs: &Inputs,
    models: &Option<Vec<(String, PathBuf)>>,
) -> Result<BTreeMap<String, Source>, BuildError> {
    let mut plan = BTreeMap::new();
    let mut add = |path: String, bytes: u64, source: Source| -> Result<(), BuildError> {
        check_path(&path)?;
        if is_python(&path) {
            return Err(BuildError::PythonPayload { path });
        }
        if bytes > MAX_FILE_BYTES {
            return Err(BuildError::FileTooLarge { path, bytes });
        }
        if path == MANIFEST || plan.contains_key(&path) {
            return Err(BuildError::DuplicatePath { path });
        }
        plan.insert(path, source);
        Ok(())
    };

    for (index, archive) in inputs.payload.archives.iter().enumerate() {
        for extract in &archive.extract {
            check_path(&extract.to)?;
        }
        let path = inputs.cache.join(&archive.file);
        let mut zip = open_zip(&path)?;
        for entry in 0..zip.len() {
            let file = zip
                .by_index(entry)
                .map_err(|error| BuildError::io(&path, error))?;
            if file.is_dir() {
                continue;
            }
            let name = file
                .name()
                .map_err(|error| BuildError::io(&path, error))?
                .into_owned();
            let size = file.size();
            if archive.exclude.contains(&name) || payload::skipped(&archive.skip, &name) {
                continue;
            }
            for staged in targets(archive, &name) {
                let source = Source::Entry {
                    archive: index,
                    name: name.clone(),
                };
                add(staged, size, source)?;
            }
        }
    }

    for (name, staged) in OURS {
        let path = inputs.bins.join(name);
        add(staged.to_owned(), file_len(&path)?, Source::File(path))?;
    }
    for (relative, path) in walk(&inputs.web)? {
        add(
            format!("{WEB}{relative}"),
            file_len(&path)?,
            Source::File(path),
        )?;
    }
    for (file, path) in models.iter().flatten() {
        add(
            format!("{MODELS}{file}"),
            file_len(path)?,
            Source::File(path.clone()),
        )?;
    }
    for (path, bytes) in &inputs.extra {
        add(
            path.clone(),
            bytes.len() as u64,
            Source::Bytes(bytes.clone()),
        )?;
    }
    Ok(plan)
}

/// The staged paths an archive entry goes to.
fn targets(archive: &Archive, name: &str) -> Vec<String> {
    archive
        .extract
        .iter()
        .filter_map(|extract| {
            if extract.from.ends_with('/') {
                let rest = name.strip_prefix(extract.from.as_str())?;
                Some(format!("{}{rest}", extract.to))
            } else {
                (name == extract.from).then(|| extract.to.clone())
            }
        })
        .collect()
}

/// A relative `/` path inside the tree, never in `var/` or `logs/`.
fn check_path(path: &str) -> Result<(), BuildError> {
    let reserved = || BuildError::ReservedPath {
        path: path.to_owned(),
    };
    let relative = path.trim_end_matches('/');
    if relative.is_empty() || path.starts_with('/') || path.contains(['\\', ':', '\0']) {
        return Err(reserved());
    }
    let mut parts = relative.split('/');
    let first = parts.next().unwrap_or_default().to_ascii_lowercase();
    if first == "var" || first == "logs" {
        return Err(reserved());
    }
    if relative
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(reserved());
    }
    Ok(())
}

fn is_python(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    (name.starts_with("python") && (name.ends_with(".exe") || name.ends_with(".dll")))
        || name.ends_with(".py")
}

fn open_zip(path: &Path) -> Result<zip::ZipArchive<File>, BuildError> {
    let file = File::open(path).map_err(|error| BuildError::io(path, error))?;
    zip::ZipArchive::new(file).map_err(|error| BuildError::io(path, error))
}

fn file_len(path: &Path) -> Result<u64, BuildError> {
    let meta = fs::metadata(path).map_err(|error| BuildError::io(path, error))?;
    if !meta.is_file() {
        return Err(BuildError::io(path, "not a file"));
    }
    Ok(meta.len())
}

/// Every file under `dir`, by `/` path relative to it, sorted.
fn walk(dir: &Path) -> Result<Vec<(String, PathBuf)>, BuildError> {
    fn visit(
        root: &Path,
        dir: &Path,
        files: &mut Vec<(String, PathBuf)>,
    ) -> Result<(), BuildError> {
        let entries = fs::read_dir(dir).map_err(|error| BuildError::io(dir, error))?;
        for entry in entries {
            let path = entry.map_err(|error| BuildError::io(dir, error))?.path();
            let kind = fs::symlink_metadata(&path).map_err(|error| BuildError::io(&path, error))?;
            if kind.is_dir() {
                visit(root, &path, files)?;
            } else {
                let relative = path
                    .strip_prefix(root)
                    .map_err(|error| BuildError::io(&path, error))?
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                files.push((relative, path));
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    visit(dir, dir, &mut files)?;
    files.sort();
    Ok(files)
}

fn write(
    inputs: &Inputs,
    plan: &BTreeMap<String, Source>,
    staging: &Path,
) -> Result<(), BuildError> {
    let mut zips: BTreeMap<usize, zip::ZipArchive<File>> = BTreeMap::new();
    for (path, source) in plan {
        let target = staging.join(path);
        let parent = target.parent().expect("a staged file has a parent");
        fs::create_dir_all(parent).map_err(|error| BuildError::io(parent, error))?;
        let mut out = File::create(&target).map_err(|error| BuildError::io(&target, error))?;
        match source {
            Source::Entry { archive, name } => {
                let file = &inputs.payload.archives[*archive].file;
                let zip = match zips.entry(*archive) {
                    std::collections::btree_map::Entry::Occupied(zip) => zip.into_mut(),
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(open_zip(&inputs.cache.join(file))?)
                    }
                };
                let mut entry = zip
                    .by_name(name)
                    .map_err(|error| BuildError::io(&inputs.cache.join(file), error))?;
                io::copy(&mut entry, &mut out).map_err(|error| BuildError::io(&target, error))?;
            }
            Source::File(from) => {
                let mut input = File::open(from).map_err(|error| BuildError::io(from, error))?;
                io::copy(&mut input, &mut out).map_err(|error| BuildError::io(&target, error))?;
            }
            Source::Bytes(bytes) => out
                .write_all(bytes)
                .map_err(|error| BuildError::io(&target, error))?,
        }
    }
    Ok(())
}

/// The checks that read the written tree, then the manifest.
fn finish(inputs: &Inputs, staging: &Path, models: bool) -> Result<(), BuildError> {
    check_pins(inputs, staging)?;
    resolve_imports(inputs, staging)?;
    write_manifest(inputs, staging, models, false)
}

/// Each tool the server runs matches the line the server pins for it.
fn check_pins(inputs: &Inputs, staging: &Path) -> Result<(), BuildError> {
    let pins = &inputs.pins;
    let mut pinned: Vec<(String, Option<&str>)> = vec![
        (
            "mediamtx/mediamtx.exe".to_owned(),
            payload::line_pin(&pins.mediamtx, "windows-amd64"),
        ),
        (
            "tools/colmap/cuda/bin/colmap.exe".to_owned(),
            payload::line_pin(&pins.colmap, "cuda"),
        ),
        (
            "tools/colmap/cpu/bin/colmap.exe".to_owned(),
            payload::line_pin(&pins.colmap, "cpu"),
        ),
    ];
    for name in payload::predictor_dlls(&pins.predictor) {
        let line = payload::line_pin(&pins.predictor, &name);
        pinned.push((format!("tools/predictor/{name}"), line));
    }
    for (path, line) in pinned {
        let file = staging.join(&path);
        let matches = match line {
            Some(sha256) => file.is_file() && sha256_file(&file)? == sha256.to_ascii_lowercase(),
            None => file.is_file(),
        };
        if !matches {
            return Err(BuildError::PinMismatch { path });
        }
    }
    Ok(())
}

/// Every import of every shipped PE resolves on a PC with nothing but Windows and this tree.
/// A missing VC++ runtime DLL is first copied from `vc_redist` beside the PE that imports it.
fn resolve_imports(inputs: &Inputs, staging: &Path) -> Result<(), BuildError> {
    let redist: BTreeMap<String, (String, PathBuf)> = walk(&inputs.vc_redist)?
        .into_iter()
        .filter(|(relative, _)| !relative.contains('/'))
        .map(|(name, path)| (name.to_ascii_lowercase(), (name, path)))
        .collect();
    let mut files: BTreeSet<String> = walk(staging)?
        .into_iter()
        .map(|(relative, _)| relative)
        .collect();
    let mut queue: Vec<String> = files
        .iter()
        .filter(|path| is_pe_name(path))
        .cloned()
        .collect();
    queue.reverse();
    while let Some(path) = queue.pop() {
        let file = staging.join(&path);
        let Some(imports) = pe::imports(&file).map_err(|error| BuildError::io(&file, error))?
        else {
            continue;
        };
        for dll in imports {
            if resolves(&files, &path, &dll) {
                continue;
            }
            let Some((name, from)) = redist.get(&dll.to_ascii_lowercase()) else {
                return Err(BuildError::UnresolvedImport { exe: path, dll });
            };
            let copy = format!("{}{name}", dir_of(&path));
            let target = staging.join(&copy);
            fs::copy(from, &target).map_err(|error| BuildError::io(&target, error))?;
            files.insert(copy.clone());
            queue.push(copy);
        }
    }
    Ok(())
}

fn is_pe_name(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".exe") || lower.ends_with(".dll")
}

/// `a/b/` of `a/b/c.dll`, and the empty string at the root.
fn dir_of(path: &str) -> &str {
    path.rfind('/').map_or("", |at| &path[..=at])
}

fn resolves(files: &BTreeSet<String>, importer: &str, dll: &str) -> bool {
    let lower = dll.to_ascii_lowercase();
    if SYSTEM_DLLS.contains(&lower.as_str())
        || lower.starts_with("api-ms-win-")
        || lower.starts_with("ext-ms-win-")
    {
        return true;
    }
    if lower == "nvcuda.dll" {
        return CUDA_ROOTS.iter().any(|root| importer.starts_with(root));
    }
    let present_in = |dir: &str| {
        files
            .iter()
            .any(|file| dir_of(file) == dir && file[dir.len()..].eq_ignore_ascii_case(dll))
    };
    if present_in(dir_of(importer)) {
        return true;
    }
    // A DLL a program loads also finds what sits beside that program.
    let importer_lower = importer.to_ascii_lowercase();
    if importer_lower.ends_with(".dll")
        && let Some(root) = TOOL_ROOTS.iter().find(|root| importer.starts_with(*root))
    {
        let program_dirs: BTreeSet<&str> = files
            .iter()
            .filter(|file| file.starts_with(root) && file.to_ascii_lowercase().ends_with(".exe"))
            .map(|file| dir_of(file))
            .collect();
        return program_dirs.into_iter().any(present_in);
    }
    false
}

#[derive(Serialize)]
struct Manifest {
    kind: &'static str,
    schema: u32,
    version: String,
    build_sha: String,
    profile: &'static str,
    signed: bool,
    components: BTreeMap<&'static str, serde_json::Value>,
    licenses: Vec<License>,
    files: BTreeMap<String, ManifestFile>,
}

#[derive(Serialize)]
struct License {
    component: String,
    license: String,
    source: String,
}

#[derive(Serialize)]
struct ManifestFile {
    sha256: String,
    size: u64,
}

/// Writes `release_manifest.json` for the tree as it is on disk.
pub(crate) fn write_manifest(
    inputs: &Inputs,
    tree: &Path,
    models: bool,
    signed: bool,
) -> Result<(), BuildError> {
    let mut files = BTreeMap::new();
    for (relative, path) in walk(tree)? {
        if relative == MANIFEST {
            continue;
        }
        let size = file_len(&path)?;
        files.insert(
            relative,
            ManifestFile {
                sha256: sha256_file(&path)?,
                size,
            },
        );
    }
    let pins = &inputs.pins;
    let archives = |component: Component| -> Vec<&Archive> {
        inputs
            .payload
            .archives
            .iter()
            .filter(|archive| archive.component == component)
            .collect()
    };
    let from_payload = |component: Component| {
        let archives = archives(component);
        let version = archives
            .iter()
            .find_map(|archive| archive.version.clone())
            .unwrap_or_else(|| "unknown".to_owned());
        let files: Vec<&str> = archives
            .iter()
            .map(|archive| archive.file.as_str())
            .collect();
        serde_json::json!({ "version": version, "archives": files })
    };
    let from_pin = |component: Component, pin: &str| {
        let mut value = from_payload(component);
        if let Some(version) = payload::version(pin) {
            value["version"] = version.into();
        }
        value
    };
    let vc_runtime = fs::read(inputs.vc_redist.join("vcruntime140.dll"))
        .ok()
        .and_then(|bytes| pe::file_version(&bytes))
        .unwrap_or_else(|| "unknown".to_owned());
    let components = BTreeMap::from([
        ("mediamtx", from_pin(Component::Mediamtx, &pins.mediamtx)),
        ("colmap", from_pin(Component::Colmap, &pins.colmap)),
        (
            "onnxruntime",
            from_pin(Component::Onnxruntime, &pins.predictor),
        ),
        ("cuda", from_payload(Component::Cuda)),
        ("cudnn", from_payload(Component::Cudnn)),
        ("vc_runtime", serde_json::json!({ "version": vc_runtime })),
        (
            "predictor_models",
            serde_json::json!({ "present": models, "table": "predictor@1" }),
        ),
    ]);
    let mut licenses: Vec<License> = inputs
        .payload
        .archives
        .iter()
        .map(|archive| License {
            component: archive.component.name().to_owned(),
            license: archive.license.clone(),
            source: archive.url.clone(),
        })
        .collect();
    licenses.push(License {
        component: "vc_runtime".to_owned(),
        license: "Microsoft Visual C++ Redistributable".to_owned(),
        source: "https://learn.microsoft.com/cpp/windows/redistributing-visual-cpp-files"
            .to_owned(),
    });
    let manifest = Manifest {
        kind: "simi-gcs-windows-release",
        schema: 1,
        version: inputs.version.clone(),
        build_sha: if inputs.build_sha.is_empty() {
            "unknown".to_owned()
        } else {
            inputs.build_sha.clone()
        },
        profile: inputs.profile.name(),
        signed,
        components,
        licenses,
        files,
    };
    let mut text = serde_json::to_string_pretty(&manifest).expect("the manifest serializes");
    text.push('\n');
    let path = tree.join(MANIFEST);
    fs::write(&path, text).map_err(|error| BuildError::io(&path, error))
}

/// The sha256 of a file, as lower-case hex.
pub fn sha256_file(path: &Path) -> Result<String, BuildError> {
    let mut file = File::open(path).map_err(|error| BuildError::io(path, error))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| BuildError::io(path, error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_paths() {
        for bad in [
            "var/gcs.db",
            "VAR/x",
            "logs/gcs.jsonl",
            "/etc/x",
            "C:/x",
            "a/../b",
            "./a",
            "a\\b",
            "",
        ] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
        for good in ["tools/predictor/", "mediamtx/mediamtx.exe", "variant/x"] {
            assert_eq!(check_path(good), Ok(()), "{good}");
        }
    }

    #[test]
    fn a_plugin_finds_what_sits_beside_its_program() {
        let files: BTreeSet<String> = [
            "tools/colmap/cpu/bin/colmap.exe",
            "tools/colmap/cpu/bin/Qt6Core.dll",
            "tools/colmap/cpu/plugins/platforms/qwindows.dll",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let plugin = "tools/colmap/cpu/plugins/platforms/qwindows.dll";
        assert!(resolves(&files, plugin, "Qt6Core.dll"));
        assert!(!resolves(&files, plugin, "Qt6Gui.dll"));
        assert!(!resolves(
            &files,
            "tools/colmap/cpu/bin/colmap.exe",
            "nvcuda.dll"
        ));
        assert!(resolves(
            &files,
            "tools/colmap/cuda/bin/colmap.exe",
            "nvcuda.dll"
        ));
    }
}
