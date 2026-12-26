//! The release builder on small fixture archives and pin texts (G8-04 B1-B11).

mod support;

use std::path::Path;

use simi_installer::{BuildError, Component, Payload, Profile, stage};
#[cfg(windows)]
use simi_installer::{Signing, build};
use support::{
    CPU_COLMAP_DIR, CUDA_COLMAP_DIR, CUDA_DLLS, CUDNN, CUDNN_BIN, CUDNN_DIR, Fixture, MEDIAMTX,
    ORT, ORT_DIR, ORT_DLLS, OURS, assert_manifest_matches_tree, assert_out_empty, dll, exe,
    is_python, read_manifest, sha256, tree_files,
};

#[test]
fn manifest_lists_exactly_the_staged_tree() {
    let fixture = Fixture::new();
    let staged = stage(&fixture.inputs(Profile::Ci)).expect("the fixture stages");
    assert_manifest_matches_tree(&staged.tree);

    let files = tree_files(&staged.tree);
    for path in OURS {
        assert!(files.contains_key(path), "{path} staged: {files:?}");
    }
    assert!(files.contains_key("web/apps/gcs/dist/index.html"));
    assert!(files.contains_key("mediamtx/mediamtx.exe"));
    assert!(files.contains_key("tools/colmap/cuda/bin/colmap.exe"));
    assert!(files.contains_key("tools/colmap/cpu/bin/colmap.exe"));
    assert!(
        !files.keys().any(|path| path.contains('\\')),
        "paths use /: {files:?}"
    );

    let (_, manifest) = read_manifest(&staged.tree);
    assert_eq!(manifest["kind"], "simi-gcs-windows-release", "{manifest}");
    assert_eq!(manifest["schema"], 1);
    assert_eq!(manifest["version"], support::VERSION);
    assert_eq!(manifest["profile"], "ci");
    assert_eq!(manifest["signed"], false);
    assert!(manifest["build_sha"].is_string(), "{manifest}");
    for component in ["mediamtx", "colmap", "onnxruntime", "cuda", "cudnn"] {
        assert!(
            manifest["components"][component].is_object(),
            "{component}: {manifest}"
        );
    }
    assert!(manifest["components"]["vc_runtime"]["version"].is_string());
    assert!(manifest["licenses"].is_array(), "{manifest}");
}

#[test]
fn payload_never_writes_operator_data() {
    let refused = [
        "var/gcs.db",
        "logs/gcs.jsonl",
        "/etc/simi.dll",
        "C:/Windows/simi.dll",
        "../outside.dll",
    ];
    for target in refused {
        let mut fixture = Fixture::new();
        fixture
            .archive(MEDIAMTX)
            .extract
            .push(("LICENSE".into(), target.into()));
        let error = stage(&fixture.inputs(Profile::Ci)).expect_err(target);
        assert_eq!(
            error,
            BuildError::ReservedPath {
                path: target.into()
            }
        );
        assert_eq!(error.code(), "reserved_path");
        assert_out_empty(&fixture.out());
    }

    let mut fixture = Fixture::new();
    fixture.archive(support::COLMAP_CPU).entry(
        &format!("{CPU_COLMAP_DIR}../../../var/gcs.db"),
        b"replaced".to_vec(),
    );
    let error = stage(&fixture.inputs(Profile::Ci)).expect_err("an entry climbing out");
    assert!(
        matches!(error, BuildError::ReservedPath { .. }),
        "{error:?}"
    );
    assert_out_empty(&fixture.out());
    assert!(
        !fixture.root.path().join("var").exists() && !fixture.root.path().join("tools").exists(),
        "nothing written beside the out dir"
    );
}

#[test]
fn archive_hash_mismatch_refuses() {
    for file in [MEDIAMTX, ORT, CUDNN] {
        let mut fixture = Fixture::new();
        fixture.archive(file).pinned_sha256 = Some(sha256(b"some other archive"));
        let error = stage(&fixture.inputs(Profile::Ci)).expect_err(file);
        assert_eq!(error, BuildError::ArchiveMismatch { file: file.into() });
        assert_eq!(error.code(), "archive_mismatch");
        assert_out_empty(&fixture.out());
    }
}

#[test]
fn tools_match_server_pins() {
    let pinned = [
        "mediamtx/mediamtx.exe",
        "tools/colmap/cuda/bin/colmap.exe",
        "tools/colmap/cpu/bin/colmap.exe",
        "tools/predictor/onnxruntime.dll",
        "tools/predictor/onnxruntime_providers_cuda.dll",
        "tools/predictor/onnxruntime_providers_shared.dll",
    ];
    for path in pinned {
        let mut fixture = Fixture::new();
        fixture
            .tool_pins
            .insert(path.into(), sha256(b"another build"));
        let error = stage(&fixture.inputs(Profile::Ci)).expect_err(path);
        assert_eq!(error, BuildError::PinMismatch { path: path.into() });
        assert_eq!(error.code(), "pin_mismatch");
    }

    let fixture = Fixture::new();
    let staged = stage(&fixture.inputs(Profile::Ci)).expect("the fixture stages");
    for (path, bytes) in fixture.staged_from_archives() {
        assert_eq!(
            std::fs::read(staged.tree.join(&path)).unwrap(),
            bytes,
            "{path} is staged byte for byte"
        );
    }
}

#[test]
fn predictor_models_follow_profile() {
    let fixture = Fixture::new();
    let mut inputs = fixture.inputs(Profile::Release);
    inputs.models = None;
    assert_eq!(stage(&inputs).unwrap_err(), BuildError::ModelsMissing);
    assert_eq!(BuildError::ModelsMissing.code(), "models_missing");

    let mut fixture = Fixture::new();
    fixture
        .model_pins
        .insert("dino".into(), sha256(b"another export"));
    let error = stage(&fixture.inputs(Profile::Release)).unwrap_err();
    assert_eq!(
        error,
        BuildError::ModelMismatch {
            file: "dino.onnx".into()
        }
    );
    assert_eq!(error.code(), "model_mismatch");

    let fixture = Fixture::new();
    let staged = stage(&fixture.inputs(Profile::Release)).expect("a release with its models");
    for (file, bytes) in &fixture.models {
        assert_eq!(
            &std::fs::read(staged.tree.join("tools/predictor/models").join(file)).unwrap(),
            bytes
        );
    }
    let (_, manifest) = read_manifest(&staged.tree);
    assert_eq!(manifest["profile"], "release");
    assert_eq!(
        manifest["components"]["predictor_models"],
        serde_json::json!({ "present": true, "table": "predictor@1" })
    );

    let fixture = Fixture::new();
    let staged = stage(&fixture.inputs(Profile::Ci)).expect("a ci build");
    assert!(!staged.tree.join("tools/predictor/models").exists());
    let (_, manifest) = read_manifest(&staged.tree);
    assert_eq!(
        manifest["components"]["predictor_models"],
        serde_json::json!({ "present": false, "table": "predictor@1" })
    );
}

/// `Get-AuthenticodeSignature` status of each file, `NotSigned` for none.
#[cfg(windows)]
fn signature_status(files: &[std::path::PathBuf]) -> Vec<String> {
    let list = files
        .iter()
        .map(|file| format!("'{}'", file.display().to_string().replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        "@({list}) | ForEach-Object {{ (Get-AuthenticodeSignature -LiteralPath $_).Status.ToString() }}"
    );
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let statuses: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(statuses.len(), files.len(), "{statuses:?}");
    statuses
}

/// The thumbprint of the runner-made code signing certificate `installer.yml` creates.
#[cfg(windows)]
fn test_thumbprint() -> String {
    std::env::var("SIMI_SIGN_THUMBPRINT")
        .expect("SIMI_SIGN_THUMBPRINT names the test code signing certificate")
}

#[cfg(windows)]
fn signed_ci_build(fixture: &Fixture) -> simi_installer::Release {
    let signing = Signing {
        thumbprint: test_thumbprint(),
        timestamp_url: None,
    };
    build(&fixture.inputs(Profile::Ci), Some(&signing)).expect("a signed ci build")
}

#[cfg(windows)]
#[test]
#[ignore = "needs signtool, WiX and SIMI_SIGN_THUMBPRINT; installer.yml runs it"]
fn release_requires_signing_and_signs_only_ours() {
    let fixture = Fixture::new();
    let inputs = fixture.inputs(Profile::Release);
    assert_eq!(
        build(&inputs, None).unwrap_err(),
        BuildError::UnsignedRelease
    );
    assert_eq!(BuildError::UnsignedRelease.code(), "unsigned_release");
    assert_out_empty(&fixture.out());
    let no_timestamp = Signing {
        thumbprint: test_thumbprint(),
        timestamp_url: None,
    };
    assert_eq!(
        build(&inputs, Some(&no_timestamp)).unwrap_err(),
        BuildError::UnsignedRelease
    );
    assert_out_empty(&fixture.out());

    let fixture = Fixture::new();
    let release = signed_ci_build(&fixture);
    assert_eq!(
        release.dir.file_name().unwrap(),
        format!("simi-gcs-{}-x64", support::VERSION).as_str()
    );
    assert_eq!(
        std::fs::read(release.dir.join("release_manifest.json")).unwrap(),
        std::fs::read(release.tree.join("release_manifest.json")).unwrap(),
        "the release folder carries the installed manifest"
    );
    assert_manifest_matches_tree(&release.tree);
    assert_eq!(read_manifest(&release.tree).1["signed"], true);

    let mut files: Vec<std::path::PathBuf> = tree_files(&release.tree)
        .into_keys()
        .filter(|path| path.ends_with(".exe") || path.ends_with(".dll"))
        .map(|path| release.tree.join(path))
        .collect();
    files.push(release.msi.clone());
    files.extend(release.cabs.iter().cloned());
    assert!(!release.cabs.is_empty(), "the MSI has external cabs");
    let statuses = signature_status(&files);
    for (file, status) in files.iter().zip(&statuses) {
        let relative = file
            .strip_prefix(&release.tree)
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .ok();
        let ours = relative.as_deref().is_none_or(|path| OURS.contains(&path));
        assert_eq!(
            status != "NotSigned",
            ours,
            "{}: {status}; only our binaries, the MSI and the cabs are signed",
            file.display()
        );
    }
    for (path, bytes) in fixture.staged_from_archives() {
        assert_eq!(
            std::fs::read(release.tree.join(&path)).unwrap(),
            bytes,
            "{path} is never re-signed"
        );
    }
}

#[test]
fn pe_imports_resolve_on_a_clean_pc() {
    let fixture = Fixture::new();
    let staged = stage(&fixture.inputs(Profile::Ci)).expect("every import resolves");
    for path in [
        "vcruntime140.dll",
        "tools/predictor/vcruntime140.dll",
        "tools/colmap/cuda/bin/vcomp140.dll",
        "tools/colmap/cpu/bin/vcomp140.dll",
    ] {
        assert!(
            staged.tree.join(path).is_file(),
            "{path}: the CRT is copied beside each PE that imports it"
        );
    }

    let mut fixture = Fixture::new();
    fixture.bin(
        "simi-gcs-shell.exe",
        exe(
            &["KERNEL32.dll", "vcruntime140.dll", "missing.dll"],
            "shell",
        ),
    );
    assert_eq!(
        stage(&fixture.inputs(Profile::Ci)).unwrap_err(),
        BuildError::UnresolvedImport {
            exe: "simi-gcs-shell.exe".into(),
            dll: "missing.dll".into()
        }
    );

    let mut fixture = Fixture::new();
    fixture.archive(support::COLMAP_CPU).entry(
        &format!("{CPU_COLMAP_DIR}bin/colmap.exe"),
        exe(
            &["KERNEL32.dll", "vcomp140.dll", "nvcuda.dll"],
            "colmap cpu",
        ),
    );
    let error = stage(&fixture.inputs(Profile::Ci)).unwrap_err();
    assert_eq!(
        error,
        BuildError::UnresolvedImport {
            exe: "tools/colmap/cpu/bin/colmap.exe".into(),
            dll: "nvcuda.dll".into()
        },
        "the driver DLL passes only where CUDA runs"
    );
    assert_eq!(error.code(), "unresolved_import");

    let mut fixture = Fixture::new();
    fixture.archive(ORT).entry(
        &format!("{ORT_DIR}lib/onnxruntime_providers_shared.dll"),
        dll(&["KERNEL32.dll", "cufft64_11.dll"], "providers shared"),
    );
    assert_eq!(
        stage(&fixture.inputs(Profile::Ci)).unwrap_err(),
        BuildError::UnresolvedImport {
            exe: "tools/predictor/onnxruntime_providers_shared.dll".into(),
            dll: "cufft64_11.dll".into()
        }
    );
}

#[test]
fn file_over_cab_limit_refuses() {
    let fixture = Fixture::new();
    let inputs = fixture.inputs(Profile::Ci);
    let big = std::fs::File::create(inputs.web.join("big.bin")).unwrap();
    big.set_len(1 << 31).unwrap();
    drop(big);
    let error = stage(&inputs).unwrap_err();
    assert_eq!(
        error,
        BuildError::FileTooLarge {
            path: "web/apps/gcs/dist/big.bin".into(),
            bytes: 1 << 31
        }
    );
    assert_eq!(error.code(), "file_too_large");
}

/// The DLL names of `predictor.version`: its pinned DLL lines and its `cuda` and `cudnn` lines.
fn predictor_dlls(pin: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in pin.lines().filter(|line| !line.starts_with('#')) {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("cuda" | "cudnn") => names.extend(words.map(str::to_owned)),
            Some(name) if name.ends_with(".dll") => names.push(name.to_owned()),
            _ => {}
        }
    }
    names
}

#[test]
fn predictor_gpu_runtime_complete() {
    let mut fixture = Fixture::new();
    let staged = stage(&fixture.inputs(Profile::Ci)).expect("the fixture stages");
    let predictor = staged.tree.join("tools/predictor");
    let mut expected: Vec<String> = CUDNN_BIN.iter().map(|name| (*name).to_owned()).collect();
    expected.extend(predictor_dlls(&fixture.pins().predictor));
    for name in &expected {
        assert!(
            predictor.join(name).is_file(),
            "tools/predictor/{name} staged"
        );
    }
    assert!(
        ORT_DLLS
            .iter()
            .chain(&CUDA_DLLS)
            .all(|name| expected.iter().any(|have| have == name))
    );
    assert!(
        !predictor.join("include").exists() && !predictor.join("cudnn.h").exists(),
        "only the cuDNN archive's bin/ is shipped"
    );
    assert!(
        CUDNN_BIN.iter().all(|name| fixture
            .archive(CUDNN)
            .entries
            .iter()
            .any(|(path, _)| *path == format!("{CUDNN_DIR}bin/{name}"))),
        "the fixture cuDNN archive carries those DLLs in bin/"
    );

    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let payload = Payload::parse(
        &std::fs::read_to_string(repo.join("payload.toml")).expect("payload.toml exists"),
    )
    .expect("payload.toml parses");
    let pin = std::fs::read_to_string(repo.join("../predictor.version")).unwrap();
    let to_predictor = |archive: &simi_installer::Archive, name: &str| {
        archive.extract.iter().any(|extract| {
            extract.to == format!("tools/predictor/{name}")
                || (extract.from.ends_with('/') && extract.to == "tools/predictor/")
        })
    };
    for name in predictor_dlls(&pin) {
        assert!(
            payload.archives.iter().any(|archive| {
                matches!(
                    archive.component,
                    Component::Onnxruntime | Component::Cuda | Component::Cudnn
                ) && to_predictor(archive, &name)
            }),
            "payload.toml ships {name} into tools/predictor/"
        );
    }
    let cudnn: Vec<_> = payload
        .archives
        .iter()
        .filter(|archive| archive.component == Component::Cudnn)
        .collect();
    assert_eq!(cudnn.len(), 1, "one cuDNN archive");
    assert!(
        cudnn[0]
            .extract
            .iter()
            .any(|extract| extract.from.ends_with("/bin/") && extract.to == "tools/predictor/"),
        "the whole cuDNN bin/ goes beside the predictor: {:?}",
        cudnn[0].extract
    );
}

#[test]
fn no_python_in_payload() {
    let fixture = Fixture::new();
    let staged = stage(&fixture.inputs(Profile::Ci)).expect("the fixture stages");
    let python: Vec<String> = tree_files(&staged.tree)
        .into_keys()
        .filter(|path| is_python(path))
        .collect();
    assert!(python.is_empty(), "{python:?}");

    let carried = [
        (
            format!("{CPU_COLMAP_DIR}bin/python311.dll"),
            "tools/colmap/cpu/bin/python311.dll",
            dll(&["KERNEL32.dll"], "python311"),
        ),
        (
            format!("{CPU_COLMAP_DIR}bin/python.exe"),
            "tools/colmap/cpu/bin/python.exe",
            exe(&["KERNEL32.dll"], "python"),
        ),
        (
            format!("{CUDA_COLMAP_DIR}scripts/database.py"),
            "tools/colmap/cuda/scripts/database.py",
            b"import sqlite3\n".to_vec(),
        ),
    ];
    for (entry, staged_path, bytes) in carried {
        let archive = if entry.starts_with(CPU_COLMAP_DIR) {
            support::COLMAP_CPU
        } else {
            support::COLMAP_CUDA
        };
        let mut fixture = Fixture::new();
        fixture.archive(archive).entry(&entry, bytes.clone());
        let error = stage(&fixture.inputs(Profile::Ci)).expect_err(&entry);
        assert_eq!(
            error,
            BuildError::PythonPayload {
                path: staged_path.into()
            }
        );
        assert_eq!(error.code(), "python_payload");
        assert_out_empty(&fixture.out());

        let mut fixture = Fixture::new();
        fixture.archive(archive).entry(&entry, bytes);
        fixture.archive(archive).exclude.push(entry.clone());
        let staged = stage(&fixture.inputs(Profile::Ci)).expect("an excluded path is skipped");
        assert!(!staged.tree.join(staged_path).exists(), "{staged_path}");
    }
}

/// `MsiGetFileSignatureInformation`'s hash of each file, as hex, and the `Media` and
/// `MsiDigitalSignature` rows of `msi`, through `msi.dll`.
#[cfg(windows)]
fn msi_signature_rows(msi: &Path, cabs: &[std::path::PathBuf]) -> String {
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class SimiMsi {
    [DllImport("msi.dll", CharSet = CharSet.Unicode)]
    static extern uint MsiOpenDatabase(string path, IntPtr persist, out IntPtr db);
    [DllImport("msi.dll", CharSet = CharSet.Unicode)]
    static extern uint MsiDatabaseOpenView(IntPtr db, string query, out IntPtr view);
    [DllImport("msi.dll")]
    static extern uint MsiViewExecute(IntPtr view, IntPtr record);
    [DllImport("msi.dll")]
    static extern uint MsiViewFetch(IntPtr view, out IntPtr record);
    [DllImport("msi.dll", CharSet = CharSet.Unicode)]
    static extern uint MsiRecordGetString(IntPtr record, uint field, StringBuilder value, ref uint size);
    [DllImport("msi.dll")]
    static extern uint MsiRecordReadStream(IntPtr record, uint field, byte[] buffer, ref uint size);
    [DllImport("msi.dll")]
    static extern uint MsiRecordDataSize(IntPtr record, uint field);
    [DllImport("msi.dll")]
    static extern uint MsiCloseHandle(IntPtr handle);
    [DllImport("msi.dll", CharSet = CharSet.Unicode)]
    static extern int MsiGetFileSignatureInformation(string path, uint flags, out IntPtr cert, byte[] hash, ref uint size);

    static string Text(IntPtr record, uint field) {
        uint size = 0;
        var empty = new StringBuilder(1);
        MsiRecordGetString(record, field, empty, ref size);
        size += 1;
        var value = new StringBuilder((int)size);
        if (MsiRecordGetString(record, field, value, ref size) != 0) throw new Exception("MsiRecordGetString");
        return value.ToString();
    }

    public static string Rows(string path, string query, uint fields, uint stream) {
        IntPtr db, view, record;
        if (MsiOpenDatabase(path, IntPtr.Zero, out db) != 0) throw new Exception("MsiOpenDatabase " + path);
        var lines = new StringBuilder();
        uint opened = MsiDatabaseOpenView(db, query, out view);
        if (opened != 0) { MsiCloseHandle(db); return ""; }
        MsiViewExecute(view, IntPtr.Zero);
        while (MsiViewFetch(view, out record) == 0) {
            var line = new StringBuilder();
            for (uint field = 1; field <= fields; field++) {
                if (field > 1) line.Append('|');
                if (field == stream) {
                    uint size = MsiRecordDataSize(record, field);
                    var bytes = new byte[size];
                    MsiRecordReadStream(record, field, bytes, ref size);
                    line.Append(BitConverter.ToString(bytes, 0, (int)size).Replace("-", "").ToLowerInvariant());
                } else {
                    line.Append(Text(record, field));
                }
            }
            lines.AppendLine(line.ToString());
            MsiCloseHandle(record);
        }
        MsiCloseHandle(view);
        MsiCloseHandle(db);
        return lines.ToString();
    }

    public static string FileHash(string path) {
        IntPtr cert;
        uint size = 256;
        var hash = new byte[size];
        int result = MsiGetFileSignatureInformation(path, 1, out cert, hash, ref size);
        if (result == unchecked((int)0x800700EA)) {
            hash = new byte[size];
            result = MsiGetFileSignatureInformation(path, 1, out cert, hash, ref size);
        }
        if (result != 0) throw new Exception("MsiGetFileSignatureInformation " + result + " " + path);
        return BitConverter.ToString(hash, 0, (int)size).Replace("-", "").ToLowerInvariant();
    }
}
'@
$msi = $args[0]
"media"
[SimiMsi]::Rows($msi, "SELECT ``DiskId``, ``Cabinet`` FROM ``Media``", 2, 0)
"signatures"
[SimiMsi]::Rows($msi, "SELECT ``Table``, ``SignObject``, ``Hash`` FROM ``MsiDigitalSignature``", 3, 3)
"cabs"
foreach ($cab in $args[1..($args.Count - 1)]) { (Split-Path -Leaf $cab) + "|" + [SimiMsi]::FileHash($cab) }
"#;
    let script = std::env::temp_dir().join(format!("simi-msi-rows-{}.ps1", std::process::id()));
    std::fs::write(&script, SCRIPT).unwrap();
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .arg(msi)
        .args(cabs)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&script);
    assert!(output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[cfg(windows)]
#[test]
#[ignore = "needs signtool, WiX and SIMI_SIGN_THUMBPRINT; installer.yml runs it"]
fn cabs_signed_into_msi() {
    let fixture = Fixture::new();
    let release = signed_ci_build(&fixture);
    let rows = msi_signature_rows(&release.msi, &release.cabs);
    let section = |name: &str| -> Vec<Vec<String>> {
        rows.lines()
            .map(str::trim)
            .skip_while(|line| *line != name)
            .skip(1)
            .take_while(|line| !["media", "signatures", "cabs"].contains(line))
            .filter(|line| !line.is_empty())
            .map(|line| line.split('|').map(str::to_owned).collect())
            .collect()
    };
    let media = section("media");
    let signatures = section("signatures");
    let cab_hashes = section("cabs");
    let cabinets: Vec<&Vec<String>> = media.iter().filter(|row| !row[1].is_empty()).collect();
    assert!(!cabinets.is_empty(), "{rows}");
    assert_eq!(cabinets.len(), release.cabs.len(), "{rows}");
    for row in cabinets {
        let (disk, cabinet) = (&row[0], &row[1]);
        assert!(!cabinet.starts_with('#'), "{cabinet} is external");
        let signed = signatures
            .iter()
            .find(|signature| signature[0] == "Media" && &signature[1] == disk)
            .unwrap_or_else(|| panic!("no MsiDigitalSignature row for disk {disk}: {rows}"));
        let hash = &cab_hashes
            .iter()
            .find(|cab| cab[0].eq_ignore_ascii_case(cabinet))
            .unwrap_or_else(|| panic!("{cabinet} not in the release folder: {rows}"))[1];
        assert!(!hash.is_empty());
        assert_eq!(
            &signed[2], hash,
            "the MSI holds the hash of the signed {cabinet}"
        );
    }
    let status = signature_status(std::slice::from_ref(&release.msi));
    assert_ne!(
        status[0], "NotSigned",
        "the MSI is signed after the inscribe"
    );
}
