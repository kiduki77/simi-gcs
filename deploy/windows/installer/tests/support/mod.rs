//! Small fixture inputs for the builder: generated PE files with chosen imports, stored zips,
//! and pin texts in the format of `deploy/windows/*.version` computed from the fixture bytes.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use simi_installer::{Inputs, Payload, Pins, Profile};

pub const VERSION: &str = "1.2.3";
/// The staged paths of our own binaries.
pub const OURS: [&str; 3] = [
    "simi-gcs.exe",
    "simi-gcs-shell.exe",
    "tools/predictor/simi-predictor.exe",
];

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A minimal PE32+ image with one `.idata` section that imports one function from each of
/// `imports`. `tag` goes into the section so that every fixture file has its own bytes.
pub fn pe(imports: &[&str], tag: &str, dll: bool) -> Vec<u8> {
    const SECTION_RVA: u32 = 0x1000;
    const HEADERS: usize = 0x200;
    let rva = |offset: usize| SECTION_RVA + u32::try_from(offset).unwrap();
    let descriptors = (imports.len() + 1) * 20;
    let mut section = vec![0u8; descriptors];
    for (index, name) in imports.iter().enumerate() {
        section.resize(section.len().next_multiple_of(8), 0);
        let lookup = section.len();
        section.extend([0u8; 16]);
        let address = section.len();
        section.extend([0u8; 16]);
        let hint = section.len();
        section.extend(b"\0\0f\0");
        let dll_name = section.len();
        section.extend(name.as_bytes());
        section.push(0);
        if section.len() % 2 == 1 {
            section.push(0);
        }
        let thunk = u64::from(rva(hint)).to_le_bytes();
        section[lookup..lookup + 8].copy_from_slice(&thunk);
        section[address..address + 8].copy_from_slice(&thunk);
        let descriptor = index * 20;
        section[descriptor..descriptor + 4].copy_from_slice(&rva(lookup).to_le_bytes());
        section[descriptor + 12..descriptor + 16].copy_from_slice(&rva(dll_name).to_le_bytes());
        section[descriptor + 16..descriptor + 20].copy_from_slice(&rva(address).to_le_bytes());
    }
    section.extend(tag.as_bytes());
    section.push(0);
    let virtual_size = u32::try_from(section.len()).unwrap();
    section.resize(section.len().div_ceil(0x200) * 0x200, 0);
    let raw_size = u32::try_from(section.len()).unwrap();
    let image_size = SECTION_RVA + virtual_size.div_ceil(0x1000) * 0x1000;

    let mut image = vec![0u8; HEADERS];
    image[0..2].copy_from_slice(b"MZ");
    image[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
    image[0x40..0x44].copy_from_slice(b"PE\0\0");
    let coff = 0x44;
    let put16 = |image: &mut Vec<u8>, at: usize, value: u16| {
        image[at..at + 2].copy_from_slice(&value.to_le_bytes());
    };
    let put32 = |image: &mut Vec<u8>, at: usize, value: u32| {
        image[at..at + 4].copy_from_slice(&value.to_le_bytes());
    };
    let put64 = |image: &mut Vec<u8>, at: usize, value: u64| {
        image[at..at + 8].copy_from_slice(&value.to_le_bytes());
    };
    put16(&mut image, coff, 0x8664);
    put16(&mut image, coff + 2, 1);
    put16(&mut image, coff + 16, 240);
    put16(&mut image, coff + 18, if dll { 0x2022 } else { 0x0022 });
    let optional = coff + 20;
    put16(&mut image, optional, 0x20b);
    image[optional + 2] = 14;
    put32(&mut image, optional + 8, raw_size);
    put32(&mut image, optional + 20, SECTION_RVA);
    put64(
        &mut image,
        optional + 24,
        if dll { 0x1_8000_0000 } else { 0x1_4000_0000 },
    );
    put32(&mut image, optional + 32, 0x1000);
    put32(&mut image, optional + 36, 0x200);
    put16(&mut image, optional + 40, 6);
    put16(&mut image, optional + 48, 6);
    put32(&mut image, optional + 56, image_size);
    put32(&mut image, optional + 60, u32::try_from(HEADERS).unwrap());
    put16(&mut image, optional + 68, 3);
    put16(&mut image, optional + 70, 0x8160);
    put64(&mut image, optional + 72, 0x10_0000);
    put64(&mut image, optional + 80, 0x1000);
    put64(&mut image, optional + 88, 0x10_0000);
    put64(&mut image, optional + 96, 0x1000);
    put32(&mut image, optional + 108, 16);
    let import_directory = optional + 112 + 8;
    put32(&mut image, import_directory, SECTION_RVA);
    put32(
        &mut image,
        import_directory + 4,
        u32::try_from(descriptors).unwrap(),
    );
    let header = optional + 240;
    image[header..header + 8].copy_from_slice(b".idata\0\0");
    put32(&mut image, header + 8, virtual_size);
    put32(&mut image, header + 12, SECTION_RVA);
    put32(&mut image, header + 16, raw_size);
    put32(&mut image, header + 20, u32::try_from(HEADERS).unwrap());
    put32(&mut image, header + 36, 0xc000_0040);
    image.extend(section);
    image
}

pub fn exe(imports: &[&str], tag: &str) -> Vec<u8> {
    pe(imports, tag, false)
}

pub fn dll(imports: &[&str], tag: &str) -> Vec<u8> {
    pe(imports, tag, true)
}

pub fn zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (path, bytes) in entries {
        writer.start_file(path.as_str(), options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

#[derive(Debug, Clone)]
pub enum ArchivePin {
    /// The archive's name on a comment line of the component's pin file.
    Line(String),
    /// `sha256` in `payload.toml`, for archives no pin file names (NVIDIA).
    Payload,
}

#[derive(Debug, Clone)]
pub struct ArchiveSpec {
    pub component: &'static str,
    pub file: String,
    pub pin: ArchivePin,
    /// Pins this sha256 instead of the archive's own.
    pub pinned_sha256: Option<String>,
    pub entries: Vec<(String, Vec<u8>)>,
    pub extract: Vec<(String, String)>,
    pub exclude: Vec<String>,
}

impl ArchiveSpec {
    pub fn entry(&mut self, path: &str, bytes: Vec<u8>) {
        match self.entries.iter_mut().find(|(have, _)| have == path) {
            Some(entry) => entry.1 = bytes,
            None => self.entries.push((path.to_owned(), bytes)),
        }
    }
}

pub const MEDIAMTX: &str = "mediamtx_v1.22.1_windows_amd64.zip";
pub const COLMAP_CUDA: &str = "colmap-x64-windows-cuda.zip";
pub const COLMAP_CPU: &str = "colmap-x64-windows-nocuda.zip";
pub const ORT: &str = "onnxruntime-win-x64-gpu-1.23.2.zip";
pub const CUDART: &str = "cuda_cudart-windows-x86_64-12.9.79-archive.zip";
pub const CUBLAS: &str = "libcublas-windows-x86_64-12.9.1.4-archive.zip";
pub const CUDNN: &str = "cudnn-windows-x86_64-9.10.2.21_cuda12-archive.zip";
pub const CUDA_COLMAP_DIR: &str = "COLMAP-4.0.4-windows-cuda/";
pub const CPU_COLMAP_DIR: &str = "COLMAP-4.0.4-windows-nocuda/";
pub const ORT_DIR: &str = "onnxruntime-win-x64-gpu-1.23.2/";
pub const CUDNN_DIR: &str = "cudnn-windows-x86_64-9.10.2.21_cuda12-archive/";
/// The DLLs of the fixture cuDNN archive's `bin/`.
pub const CUDNN_BIN: [&str; 3] = ["cudnn64_9.dll", "cudnn_ops64_9.dll", "cudnn_graph64_9.dll"];
pub const ORT_DLLS: [&str; 3] = [
    "onnxruntime.dll",
    "onnxruntime_providers_cuda.dll",
    "onnxruntime_providers_shared.dll",
];
pub const CUDA_DLLS: [&str; 2] = ["cudart64_12.dll", "cublas64_12.dll"];

/// Every input of one fixture build. Tests change it, then [`Fixture::inputs`] writes it out.
pub struct Fixture {
    pub root: tempfile::TempDir,
    pub archives: Vec<ArchiveSpec>,
    pub bins: Vec<(String, Vec<u8>)>,
    pub vc_redist: Vec<(String, Vec<u8>)>,
    pub web: Vec<(String, Vec<u8>)>,
    pub models: Vec<(String, Vec<u8>)>,
    /// Pins this sha256 for a model instead of the model's own, by table key.
    pub model_pins: BTreeMap<String, String>,
    /// Pins this sha256 on a server pin line instead of the staged file's own, by staged path.
    pub tool_pins: BTreeMap<String, String>,
}

fn text(content: &str) -> Vec<u8> {
    content.as_bytes().to_vec()
}

impl Fixture {
    pub fn new() -> Fixture {
        let kernel = "KERNEL32.dll";
        let archive = |component, file: &str, pin, entries, extract: &[(&str, &str)]| ArchiveSpec {
            component,
            file: file.to_owned(),
            pin,
            pinned_sha256: None,
            entries,
            extract: extract
                .iter()
                .map(|(from, to)| ((*from).to_owned(), (*to).to_owned()))
                .collect(),
            exclude: Vec::new(),
        };
        let at = |dir: &str, path: &str| format!("{dir}{path}");
        let archives = vec![
            archive(
                "mediamtx",
                MEDIAMTX,
                ArchivePin::Line("windows_amd64.zip".into()),
                vec![
                    ("mediamtx.exe".into(), exe(&[kernel], "mediamtx")),
                    ("mediamtx.yml".into(), text("rtsp: yes\n")),
                    ("LICENSE".into(), text("MIT License\n")),
                ],
                &[
                    ("mediamtx.exe", "mediamtx/mediamtx.exe"),
                    ("LICENSE", "licenses/mediamtx/LICENSE"),
                ],
            ),
            archive(
                "colmap",
                COLMAP_CUDA,
                ArchivePin::Line(COLMAP_CUDA.into()),
                vec![
                    (
                        at(CUDA_COLMAP_DIR, "bin/colmap.exe"),
                        exe(
                            &[kernel, "nvcuda.dll", "cudart64_12.dll", "vcomp140.dll"],
                            "colmap cuda",
                        ),
                    ),
                    (
                        at(CUDA_COLMAP_DIR, "bin/cudart64_12.dll"),
                        dll(&[kernel], "colmap cudart"),
                    ),
                    (
                        at(CUDA_COLMAP_DIR, "COLMAP.bat"),
                        text("@bin\\colmap.exe %*\n"),
                    ),
                ],
                &[(CUDA_COLMAP_DIR, "tools/colmap/cuda/")],
            ),
            archive(
                "colmap",
                COLMAP_CPU,
                ArchivePin::Line(COLMAP_CPU.into()),
                vec![
                    (
                        at(CPU_COLMAP_DIR, "bin/colmap.exe"),
                        exe(&[kernel, "vcomp140.dll"], "colmap cpu"),
                    ),
                    (
                        at(CPU_COLMAP_DIR, "COLMAP.bat"),
                        text("@bin\\colmap.exe %*\n"),
                    ),
                ],
                &[(CPU_COLMAP_DIR, "tools/colmap/cpu/")],
            ),
            archive(
                "onnxruntime",
                ORT,
                ArchivePin::Line(ORT.into()),
                vec![
                    (
                        at(ORT_DIR, "lib/onnxruntime.dll"),
                        dll(&[kernel], "onnxruntime"),
                    ),
                    (
                        at(ORT_DIR, "lib/onnxruntime_providers_shared.dll"),
                        dll(&[kernel], "providers shared"),
                    ),
                    (
                        at(ORT_DIR, "lib/onnxruntime_providers_cuda.dll"),
                        dll(
                            &[
                                kernel,
                                "onnxruntime_providers_shared.dll",
                                "cudart64_12.dll",
                                "cublas64_12.dll",
                                "cudnn64_9.dll",
                                "nvcuda.dll",
                            ],
                            "providers cuda",
                        ),
                    ),
                    (at(ORT_DIR, "lib/onnxruntime.lib"), text("not a PE\n")),
                    (at(ORT_DIR, "LICENSE"), text("MIT License\n")),
                ],
                &[
                    (
                        "onnxruntime-win-x64-gpu-1.23.2/lib/onnxruntime.dll",
                        "tools/predictor/onnxruntime.dll",
                    ),
                    (
                        "onnxruntime-win-x64-gpu-1.23.2/lib/onnxruntime_providers_cuda.dll",
                        "tools/predictor/onnxruntime_providers_cuda.dll",
                    ),
                    (
                        "onnxruntime-win-x64-gpu-1.23.2/lib/onnxruntime_providers_shared.dll",
                        "tools/predictor/onnxruntime_providers_shared.dll",
                    ),
                    (
                        "onnxruntime-win-x64-gpu-1.23.2/LICENSE",
                        "licenses/onnxruntime/LICENSE",
                    ),
                ],
            ),
            archive(
                "cuda",
                CUDART,
                ArchivePin::Payload,
                vec![
                    (
                        "cuda_cudart-windows-x86_64-12.9.79-archive/bin/cudart64_12.dll".into(),
                        dll(&[kernel], "cudart"),
                    ),
                    (
                        "cuda_cudart-windows-x86_64-12.9.79-archive/LICENSE".into(),
                        text("NVIDIA\n"),
                    ),
                ],
                &[(
                    "cuda_cudart-windows-x86_64-12.9.79-archive/bin/cudart64_12.dll",
                    "tools/predictor/cudart64_12.dll",
                )],
            ),
            archive(
                "cuda",
                CUBLAS,
                ArchivePin::Payload,
                vec![(
                    "libcublas-windows-x86_64-12.9.1.4-archive/bin/cublas64_12.dll".into(),
                    dll(&[kernel], "cublas"),
                )],
                &[(
                    "libcublas-windows-x86_64-12.9.1.4-archive/bin/cublas64_12.dll",
                    "tools/predictor/cublas64_12.dll",
                )],
            ),
            archive(
                "cudnn",
                CUDNN,
                ArchivePin::Payload,
                vec![
                    (
                        at(CUDNN_DIR, "bin/cudnn64_9.dll"),
                        dll(&[kernel, "cudnn_graph64_9.dll"], "cudnn"),
                    ),
                    (
                        at(CUDNN_DIR, "bin/cudnn_ops64_9.dll"),
                        dll(&[kernel], "cudnn ops"),
                    ),
                    (
                        at(CUDNN_DIR, "bin/cudnn_graph64_9.dll"),
                        dll(&[kernel], "cudnn graph"),
                    ),
                    (at(CUDNN_DIR, "include/cudnn.h"), text("#pragma once\n")),
                    (at(CUDNN_DIR, "LICENSE"), text("NVIDIA\n")),
                ],
                &[(
                    "cudnn-windows-x86_64-9.10.2.21_cuda12-archive/bin/",
                    "tools/predictor/",
                )],
            ),
        ];
        Fixture {
            root: tempfile::tempdir().unwrap(),
            archives,
            bins: vec![
                (
                    "simi-gcs.exe".into(),
                    exe(&[kernel, "vcruntime140.dll"], "simi-gcs"),
                ),
                (
                    "simi-gcs-shell.exe".into(),
                    exe(&[kernel, "vcruntime140.dll"], "simi-gcs-shell"),
                ),
                (
                    "simi-predictor.exe".into(),
                    exe(
                        &[kernel, "vcruntime140.dll", "onnxruntime.dll"],
                        "simi-predictor",
                    ),
                ),
            ],
            vc_redist: vec![
                ("vcruntime140.dll".into(), dll(&[kernel], "vcruntime")),
                ("msvcp140.dll".into(), dll(&[kernel], "msvcp")),
                ("vcomp140.dll".into(), dll(&[kernel], "vcomp")),
            ],
            web: vec![
                ("index.html".into(), text("<div id=\"root\"></div>")),
                ("assets/app-1234.js".into(), text("console.log(1)")),
            ],
            models: vec![
                ("backbone.onnx".into(), text("backbone model")),
                ("dino.onnx".into(), text("dino model")),
                ("head.onnx".into(), text("head model")),
            ],
            model_pins: BTreeMap::new(),
            tool_pins: BTreeMap::new(),
        }
    }

    pub fn archive(&mut self, file: &str) -> &mut ArchiveSpec {
        self.archives
            .iter_mut()
            .find(|archive| archive.file == file)
            .unwrap_or_else(|| panic!("no fixture archive {file}"))
    }

    pub fn bin(&mut self, name: &str, bytes: Vec<u8>) {
        self.bins
            .iter_mut()
            .find(|(have, _)| have == name)
            .unwrap_or_else(|| panic!("no fixture binary {name}"))
            .1 = bytes;
    }

    pub fn out(&self) -> PathBuf {
        self.root.path().join("out")
    }

    /// Each archive file as the builder stages it, by staged path, from the fixture's own
    /// reading of the extract rules.
    pub fn staged_from_archives(&self) -> BTreeMap<String, Vec<u8>> {
        let mut staged = BTreeMap::new();
        for archive in &self.archives {
            for (path, bytes) in &archive.entries {
                if archive.exclude.contains(path) {
                    continue;
                }
                for (from, to) in &archive.extract {
                    if let Some(rest) = from
                        .ends_with('/')
                        .then(|| path.strip_prefix(from.as_str()))
                        .flatten()
                    {
                        staged.insert(format!("{to}{rest}"), bytes.clone());
                    } else if path == from {
                        staged.insert(to.clone(), bytes.clone());
                    }
                }
            }
        }
        staged
    }

    fn archive_bytes(&self) -> Vec<(ArchiveSpec, Vec<u8>)> {
        self.archives
            .iter()
            .map(|archive| (archive.clone(), zip(&archive.entries)))
            .collect()
    }

    fn pinned(&self, staged: &BTreeMap<String, Vec<u8>>, path: &str) -> String {
        self.tool_pins.get(path).cloned().unwrap_or_else(|| {
            sha256(
                staged
                    .get(path)
                    .unwrap_or_else(|| panic!("the fixture stages no {path}")),
            )
        })
    }

    pub fn pins(&self) -> Pins {
        let staged = self.staged_from_archives();
        let archives = self.archive_bytes();
        let comments = |component: &str| {
            archives
                .iter()
                .filter(|(archive, _)| archive.component == component)
                .filter_map(|(archive, bytes)| match &archive.pin {
                    ArchivePin::Line(name) => Some(format!(
                        "# {name} {}\n",
                        archive
                            .pinned_sha256
                            .clone()
                            .unwrap_or_else(|| sha256(bytes))
                    )),
                    ArchivePin::Payload => None,
                })
                .collect::<String>()
        };
        let mediamtx = format!(
            "# Fixture MediaMTX pins.\n{}version 1.22.1\nwindows-amd64 {}\nlinux-amd64 {}\n",
            comments("mediamtx"),
            self.pinned(&staged, "mediamtx/mediamtx.exe"),
            sha256(b"linux"),
        );
        let colmap = format!(
            "# Fixture COLMAP pins.\n{}version 4.0.4\ncuda {}\ncpu {}\n",
            comments("colmap"),
            self.pinned(&staged, "tools/colmap/cuda/bin/colmap.exe"),
            self.pinned(&staged, "tools/colmap/cpu/bin/colmap.exe"),
        );
        let dll_lines: String = ORT_DLLS
            .iter()
            .map(|name| {
                format!(
                    "{name} {}\n",
                    self.pinned(&staged, &format!("tools/predictor/{name}"))
                )
            })
            .collect();
        let predictor = format!(
            "# Fixture ONNX Runtime pins.\n{}version 1.23.2\n{dll_lines}cuda {}\ncudnn cudnn64_9.dll\n",
            comments("onnxruntime"),
            CUDA_DLLS.join(" "),
        );
        let model_lines: String = self
            .models
            .iter()
            .map(|(file, bytes)| {
                let key = file.trim_end_matches(".onnx");
                let pin = self
                    .model_pins
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| sha256(bytes));
                format!("{key} = \"{pin}\"\n")
            })
            .collect();
        Pins {
            mediamtx,
            colmap,
            predictor,
            models: format!("version = 1\nmax_regions = 10000\n\n[models]\n{model_lines}"),
        }
    }

    pub fn payload_toml(&self) -> String {
        let quote = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
        let mut toml = String::new();
        for (archive, bytes) in self.archive_bytes() {
            toml.push_str("[[archive]]\n");
            toml.push_str(&format!("component = {}\n", quote(archive.component)));
            toml.push_str(&format!("file = {}\n", quote(&archive.file)));
            toml.push_str(&format!(
                "url = {}\n",
                quote(&format!("https://example.invalid/{}", archive.file))
            ));
            toml.push_str("license = \"MIT\"\n");
            match &archive.pin {
                ArchivePin::Line(name) => toml.push_str(&format!("pin = {}\n", quote(name))),
                ArchivePin::Payload => toml.push_str(&format!(
                    "sha256 = {}\n",
                    quote(
                        &archive
                            .pinned_sha256
                            .clone()
                            .unwrap_or_else(|| sha256(&bytes))
                    )
                )),
            }
            let exclude: Vec<String> = archive.exclude.iter().map(|path| quote(path)).collect();
            toml.push_str(&format!("exclude = [{}]\n", exclude.join(", ")));
            toml.push_str("extract = [\n");
            for (from, to) in &archive.extract {
                toml.push_str(&format!(
                    "    {{ from = {}, to = {} }},\n",
                    quote(from),
                    quote(to)
                ));
            }
            toml.push_str("]\n\n");
        }
        toml
    }

    /// Writes every input under the fixture root and returns the builder's inputs. `release`
    /// builds get `models/`; `ci` builds get none.
    #[allow(clippy::needless_update)]
    pub fn inputs(&self, profile: Profile) -> Inputs {
        let root = self.root.path();
        let write_all = |dir: &Path, files: &[(String, Vec<u8>)]| {
            let _ = std::fs::remove_dir_all(dir);
            std::fs::create_dir_all(dir).unwrap();
            for (path, bytes) in files {
                let target = dir.join(path);
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::fs::write(target, bytes).unwrap();
            }
        };
        let archives: Vec<(String, Vec<u8>)> = self
            .archive_bytes()
            .into_iter()
            .map(|(archive, bytes)| (archive.file, bytes))
            .collect();
        write_all(&root.join("bins"), &self.bins);
        write_all(&root.join("web"), &self.web);
        write_all(&root.join("cache"), &archives);
        write_all(&root.join("vc-redist"), &self.vc_redist);
        write_all(&root.join("models"), &self.models);
        Inputs {
            profile,
            version: VERSION.into(),
            bins: root.join("bins"),
            web: root.join("web"),
            cache: root.join("cache"),
            vc_redist: root.join("vc-redist"),
            models: (profile == Profile::Release).then(|| root.join("models")),
            out: self.out(),
            pins: self.pins(),
            payload: Payload::parse(&self.payload_toml()).expect("the fixture payload parses"),
            ..Inputs::default()
        }
    }
}

/// Every file under `dir` but its root `release_manifest.json`, by `/` path: sha256 and size.
pub fn tree_files(dir: &Path) -> BTreeMap<String, (String, u64)> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, (String, u64)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, files);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                let bytes = std::fs::read(&path).unwrap();
                files.insert(relative, (sha256(&bytes), bytes.len() as u64));
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(dir, dir, &mut files);
    files.remove("release_manifest.json");
    files
}

pub fn read_manifest(tree: &Path) -> (String, serde_json::Value) {
    let text = std::fs::read_to_string(tree.join("release_manifest.json")).unwrap();
    let value = serde_json::from_str(&text).unwrap();
    (text, value)
}

/// The manifest's `files` lists exactly `tree`, in sorted order in its text.
pub fn assert_manifest_matches_tree(tree: &Path) {
    let (text, manifest) = read_manifest(tree);
    let listed: BTreeMap<String, (String, u64)> = manifest["files"]
        .as_object()
        .expect("files is an object")
        .iter()
        .map(|(path, file)| {
            (
                path.clone(),
                (
                    file["sha256"].as_str().unwrap().to_owned(),
                    file["size"].as_u64().unwrap(),
                ),
            )
        })
        .collect();
    let on_disk = tree_files(tree);
    assert_eq!(
        listed, on_disk,
        "the manifest lists exactly the staged tree"
    );
    let mut last = 0;
    for path in on_disk.keys() {
        let at = text
            .find(&format!("\"{path}\""))
            .unwrap_or_else(|| panic!("{path} not in the manifest text"));
        assert!(at >= last, "{path} is out of order in the manifest text");
        last = at;
    }
}

/// The out dir holds nothing: the builder refused before writing.
pub fn assert_out_empty(out: &Path) {
    if out.exists() {
        let left: Vec<_> = std::fs::read_dir(out)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert!(left.is_empty(), "the refused build left {left:?}");
    }
}

pub fn is_python(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap().to_ascii_lowercase();
    (name.starts_with("python") && (name.ends_with(".exe") || name.ends_with(".dll")))
        || name.ends_with(".py")
}
