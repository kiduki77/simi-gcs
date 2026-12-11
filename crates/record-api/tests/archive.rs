//! Acceptance tests for the `simi-sortie-archive` v1 file (design G6-11, rows F1-F5).
//!
//! Hostile archives are built by hand with the `zip` crate and signed with `ed25519-dalek`,
//! independent of `archive::write`, so every malformed archive can be produced. ZIP header fields
//! the `zip` writer will not produce (encryption, other methods, duplicate or lying sizes) are
//! patched into the bytes afterwards.

use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey, Verifier};
use record_api::archive::{
    self, ArchiveError, ArchiveFile, ArchiveInputs, ArchiveManifest, ArchivedCamera, CameraBasis,
    CamerasJson, ContextPart, ContextStatus, DOMAIN, EndReason, Exporter, Firmware, FlownPlan,
    GcsEventLine, Holding, InvalidReason, MAX_JSON_BYTES, MAX_SORTIES, MAX_TOTAL_BYTES,
    MediaChoice, MissionItem, Origin, PlanSource, SortieContext, SortieInput, SortieJson,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_identity::{GcsIdentity, RecordDomain};
use tempfile::TempDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

const FIXTURE_DEVICE: &str = "dx-0123456789ABCDEF";
const FIXTURE_SORTIE: &str = "3-20261208T101500Z";
const FIXTURE_GENERATION: u64 = 2;
const FIXTURE_PREFIX: &str = "sorties/dx-0123456789ABCDEF/3-20261208T101500Z/g2/";
const EXPORT_ID: &str = "0123456789abcdef0123456789abcdef";
const CREATED_AT_MS: i64 = 1_765_200_000_000;
const ARMED_AT_MS: i64 = 1_765_188_900_000;
const DISARMED_AT_MS: i64 = 1_765_189_500_000;
const VIDEO_SHA256: &str = "5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef";

const EVENTS: &[u8] =
    b"{\"t_ms\":1765188900000,\"kind\":\"armed\"}\n{\"t_ms\":1765189500000,\"kind\":\"disarmed\"}\n";
const POSITION: &[u8] = b"{\"t_ms\":1765188900000,\"lat\":37.5,\"lon\":127.0,\"alt_m\":50.0}\n";
const FC_LOG: &[u8] = &[
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
];
const PHOTO: &[u8] = &[0xff, 0xd8, 0xff, 0xd9];

fn fixture_path(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The fixture signer: seed bytes `00..1f`.
fn fixture_seed() -> [u8; 32] {
    std::array::from_fn(|at| u8::try_from(at).unwrap())
}

struct Key {
    identity: GcsIdentity,
    signing: SigningKey,
    certificate: Vec<u8>,
    _dir: TempDir,
}

impl Key {
    fn from_seed(seed: [u8; 32]) -> Key {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("gcs-identity.key");
        std::fs::write(&path, format!("{}\n", b64(&seed))).unwrap();
        let (identity, _) = GcsIdentity::load_or_create(&path).unwrap();
        let certificate = identity.tls_certificate().as_ref().to_vec();
        Key {
            identity,
            signing: SigningKey::from_bytes(&seed),
            certificate,
            _dir: dir,
        }
    }

    fn fingerprint(&self) -> String {
        sha_hex(&self.certificate)
    }
}

fn fixture_file(path: &str, role: &str, bytes: &[u8]) -> ArchiveFile {
    ArchiveFile {
        path: path.to_owned(),
        role: role.to_owned(),
        sha256: sha_hex(bytes),
        bytes: bytes.len() as u64,
    }
}

/// `(path, role, bytes)` of the fixture's included files, in path order.
fn fixture_files() -> Vec<(&'static str, &'static str, &'static [u8])> {
    vec![
        ("channels/vehicle.position.jsonl", "channel", POSITION),
        ("events.jsonl", "events", EVENTS),
        ("fc/00000042.BIN", "fc_log", FC_LOG),
        ("photos/0001.jpg", "capture", PHOTO),
    ]
}

fn included() -> ContextPart {
    ContextPart {
        status: ContextStatus::Included,
    }
}

fn fixture_sortie() -> SortieJson {
    SortieJson {
        device_id: FIXTURE_DEVICE.to_owned(),
        sortie_id: FIXTURE_SORTIE.to_owned(),
        generation: FIXTURE_GENERATION,
        origin: Origin::Real,
        source_sysid: Some(3),
        armed_at_ms: Some(ARMED_AT_MS),
        disarmed_at_ms: Some(DISARMED_AT_MS),
        end_reason: EndReason::Disarm,
        holding_at_source: Holding::All,
        files: fixture_files()
            .into_iter()
            .map(|(path, role, bytes)| fixture_file(path, role, bytes))
            .collect(),
        omitted: vec![ArchiveFile {
            path: "video/0001.mp4".to_owned(),
            role: "video".to_owned(),
            sha256: VIDEO_SHA256.to_owned(),
            bytes: 1024,
        }],
        context: SortieContext {
            gcs_events: included(),
            cameras: included(),
            flown_plan: included(),
        },
    }
}

fn fixture_events() -> Vec<GcsEventLine> {
    vec![GcsEventLine {
        at_wall: 1_765_189_000_000,
        kind: "mode_changed".to_owned(),
        origin: Origin::Real,
        params: json!({"custom_mode": 3, "mode": "AUTO"}),
    }]
}

fn fixture_cameras() -> CamerasJson {
    CamerasJson {
        basis: CameraBasis::MountedAtExport,
        cameras: vec![ArchivedCamera {
            station: "gimbal-1".to_owned(),
            component: 100,
            part_id: "sony__ilx-lr1".to_owned(),
            revision: 1,
            spec: json!({"kind": "camera"}),
        }],
    }
}

fn mission_item(seq: u16, command: u16, x: i32, y: i32) -> MissionItem {
    MissionItem {
        seq,
        frame: 3,
        command,
        current: 0,
        autocontinue: 1,
        param1: 0.0,
        param2: 0.0,
        param3: 0.0,
        param4: 0.0,
        x,
        y,
        z: 50.0,
        mission_type: 0,
    }
}

fn fixture_plan() -> FlownPlan {
    FlownPlan {
        firmware: Firmware::Ardupilot,
        uploaded_at_ms: 1_765_188_800_000,
        source: Some(PlanSource {
            library_key: "fixture-plan".to_owned(),
            revision: 1,
        }),
        items: vec![
            mission_item(0, 22, 0, 0),
            mission_item(1, 16, 375_000_000, 1_270_000_000),
        ],
    }
}

fn fixture_inputs(key: &Key) -> ArchiveInputs {
    ArchiveInputs {
        export_id: EXPORT_ID.to_owned(),
        created_at_ms: CREATED_AT_MS,
        exporter: Exporter {
            gcs_id: key.identity.gcs_id().to_owned(),
            software_version: "fixture".to_owned(),
        },
        media: MediaChoice {
            photos: true,
            video: false,
        },
        sorties: vec![SortieInput {
            sortie: fixture_sortie(),
            gcs_events: Some(fixture_events()),
            cameras: Some(fixture_cameras()),
            flown_plan: Some(fixture_plan()),
        }],
    }
}

/// The bytes of each JSON entry as the writer makes them: compact, no trailing newline. JSONL
/// lines end in `\n`.
fn json_bytes<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

fn jsonl_bytes<T: serde::Serialize>(lines: &[T]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for line in lines {
        bytes.extend(serde_json::to_vec(line).unwrap());
        bytes.push(b'\n');
    }
    bytes
}

/// Every entry of the fixture except `manifest.json` and `signature.json`, by name.
fn fixture_entries() -> BTreeMap<String, Vec<u8>> {
    let mut entries = BTreeMap::new();
    for (path, _, bytes) in fixture_files() {
        entries.insert(format!("{FIXTURE_PREFIX}files/{path}"), bytes.to_vec());
    }
    entries.insert(
        format!("{FIXTURE_PREFIX}sortie.json"),
        json_bytes(&fixture_sortie()),
    );
    entries.insert(
        format!("{FIXTURE_PREFIX}gcs_events.jsonl"),
        jsonl_bytes(&fixture_events()),
    );
    entries.insert(
        format!("{FIXTURE_PREFIX}cameras.json"),
        json_bytes(&fixture_cameras()),
    );
    entries.insert(
        format!("{FIXTURE_PREFIX}flown_plan.json"),
        json_bytes(&fixture_plan()),
    );
    entries
}

fn fixture_file_reader(
    sortie: &SortieJson,
    file: &ArchiveFile,
) -> std::io::Result<Box<dyn Read + Send>> {
    assert_eq!(sortie.sortie_id, FIXTURE_SORTIE);
    let bytes = fixture_files()
        .into_iter()
        .find(|(path, _, _)| *path == file.path)
        .map(|(_, _, bytes)| bytes.to_vec())
        .ok_or_else(|| std::io::Error::other(format!("no fixture file {}", file.path)))?;
    Ok(Box::new(Cursor::new(bytes)))
}

fn entry_name<R: Read>(entry: &zip::read::ZipFile<'_, R>) -> String {
    entry.name().expect("a UTF-8 entry name").into_owned()
}

fn is_json(name: &str) -> bool {
    name.ends_with(".json") || name.ends_with(".jsonl")
}

fn view(verified: &archive::VerifiedArchive<Cursor<Vec<u8>>>) -> Value {
    json!({
        "signer_fingerprint": verified.signer_fingerprint.to_string(),
        "manifest": verified.manifest,
        "sorties": verified.sorties,
    })
}

#[test]
fn the_v1_fixture_verifies_and_is_reproducible() {
    let key = Key::from_seed(fixture_seed());
    let fixture = std::fs::read(fixture_path("minimal.simisortie"))
        .expect("tests/fixtures/minimal.simisortie is committed");
    let expected: Value =
        serde_json::from_slice(&std::fs::read(fixture_path("minimal.expected.json")).unwrap())
            .unwrap();
    assert_eq!(
        expected["signer_fingerprint"],
        key.fingerprint(),
        "the expected view names the fixture signer"
    );

    // The file, read with the zip crate and ed25519 alone.
    let entries = fixture_entries();
    let mut zip = ZipArchive::new(Cursor::new(fixture.clone())).expect("a ZIP");
    let mut names: Vec<String> = vec!["manifest.json".to_owned(), "signature.json".to_owned()];
    names.extend(entries.keys().cloned());
    let stored: Vec<String> = (0..zip.len())
        .map(|at| entry_name(&zip.by_index(at).unwrap()))
        .collect();
    assert_eq!(stored, names, "every entry once, in name order");
    for at in 0..zip.len() {
        let entry = zip.by_index(at).unwrap();
        let name = entry_name(&entry);
        assert_eq!(
            entry.last_modified(),
            Some(DateTime::DEFAULT),
            "{name} is stamped 1980-01-01 00:00:00"
        );
        let method = if is_json(&name) {
            CompressionMethod::Deflated
        } else {
            CompressionMethod::Stored
        };
        assert_eq!(entry.compression(), method, "{name}");
    }
    let read = |zip: &mut ZipArchive<Cursor<Vec<u8>>>, name: &str| {
        let mut bytes = Vec::new();
        zip.by_name(name)
            .unwrap_or_else(|_| panic!("{name} in the fixture"))
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    };
    let manifest_bytes = read(&mut zip, "manifest.json");
    let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
    assert_eq!(manifest, expected["manifest"]);
    let signature: Value = serde_json::from_slice(&read(&mut zip, "signature.json")).unwrap();
    assert_eq!(signature["format"], "simi-sortie-archive-signature");
    assert_eq!(signature["version"], 1);
    assert_eq!(signature["signer"]["certificate"], b64(&key.certificate));
    let raw: [u8; 64] = URL_SAFE_NO_PAD
        .decode(signature["signature"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    key.signing
        .verifying_key()
        .verify(
            &[DOMAIN, manifest_bytes.as_slice()].concat(),
            &ed25519_dalek::Signature::from_bytes(&raw),
        )
        .expect("the signature covers DOMAIN ‖ manifest.json");
    for (name, bytes) in &entries {
        assert_eq!(&read(&mut zip, name), bytes, "{name}");
    }

    // The reader.
    let mut verified = archive::open(Cursor::new(fixture.clone())).expect("the fixture verifies");
    assert_eq!(view(&verified), expected);
    for (name, bytes) in &entries {
        let mut out = Vec::new();
        let written = verified.extract(name, &mut out).unwrap();
        assert_eq!(&out, bytes, "{name}");
        assert_eq!(written, bytes.len() as u64);
    }

    // The writer, from the same inputs.
    let written = archive::write(
        &fixture_inputs(&key),
        fixture_file_reader,
        &key.certificate,
        |manifest| {
            key.identity
                .sign_record(RecordDomain::SortieArchiveV1, manifest)
        },
        Vec::new(),
    )
    .expect("the writer takes the fixture inputs");
    assert!(
        written == fixture,
        "the writer reproduces the fixture bytes"
    );
}

// Hand-built archives.

#[derive(Clone)]
struct Entry {
    name: String,
    bytes: Vec<u8>,
    kind: EntryKind,
}

#[derive(Clone, Copy, PartialEq)]
enum EntryKind {
    File(CompressionMethod),
    Symlink,
    Directory,
}

#[derive(Clone)]
struct DraftSortie {
    device: String,
    sortie: String,
    generation: u64,
    /// `(path, role, bytes)`.
    files: Vec<(String, String, Vec<u8>)>,
    /// The listed `bytes` of a file path, when it should differ from its real size.
    listed_bytes: BTreeMap<String, u64>,
    /// The listed sha256 of a file path, when it should differ from its real digest.
    listed_sha256: BTreeMap<String, String>,
}

impl DraftSortie {
    fn prefix(&self) -> String {
        format!(
            "sorties/{}/{}/g{}/",
            self.device, self.sortie, self.generation
        )
    }

    fn listed(&self) -> Vec<Value> {
        let mut files: Vec<Value> = self
            .files
            .iter()
            .map(|(path, role, bytes)| {
                json!({
                    "path": path,
                    "role": role,
                    "sha256": self.listed_sha256.get(path).cloned().unwrap_or_else(|| sha_hex(bytes)),
                    "bytes": self.listed_bytes.get(path).copied().unwrap_or(bytes.len() as u64),
                })
            })
            .collect();
        files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        files
    }

    fn sortie_json(&self) -> Value {
        json!({
            "device_id": self.device,
            "sortie_id": self.sortie,
            "generation": self.generation,
            "origin": "real",
            "source_sysid": 3,
            "armed_at_ms": ARMED_AT_MS,
            "disarmed_at_ms": DISARMED_AT_MS,
            "end_reason": "disarm",
            "holding_at_source": "all",
            "files": self.listed(),
            "omitted": [{"path": "video/0001.mp4", "role": "video", "sha256": VIDEO_SHA256, "bytes": 1024}],
            "context": {
                "gcs_events": {"status": "included"},
                "cameras": {"status": "included"},
                "flown_plan": {"status": "none"},
            },
        })
    }

    fn entries(&self) -> Vec<Entry> {
        let prefix = self.prefix();
        let mut entries: Vec<Entry> = self
            .files
            .iter()
            .map(|(path, _, bytes)| file_entry(&format!("{prefix}files/{path}"), bytes))
            .collect();
        entries.push(file_entry(
            &format!("{prefix}sortie.json"),
            &serde_json::to_vec(&self.sortie_json()).unwrap(),
        ));
        entries.push(file_entry(
            &format!("{prefix}gcs_events.jsonl"),
            &jsonl_bytes(&fixture_events()),
        ));
        entries.push(file_entry(
            &format!("{prefix}cameras.json"),
            &json_bytes(&fixture_cameras()),
        ));
        entries
    }
}

fn file_entry(name: &str, bytes: &[u8]) -> Entry {
    let method = if is_json(name) {
        CompressionMethod::Deflated
    } else {
        CompressionMethod::Stored
    };
    Entry {
        name: name.to_owned(),
        bytes: bytes.to_vec(),
        kind: EntryKind::File(method),
    }
}

/// An archive before it is signed and zipped. By default `open` accepts what [`Draft::build`]
/// makes of it; each test changes one thing.
#[derive(Clone)]
struct Draft {
    format: String,
    version: u32,
    sorties: Vec<DraftSortie>,
    /// Replaces the manifest's `sorties` list when set.
    manifest_sorties: Option<Value>,
    /// Zipped and listed.
    extra: Vec<Entry>,
    /// Zipped, not listed.
    unlisted: Vec<Entry>,
    /// Names listed but not zipped.
    missing: Vec<String>,
    /// The listed `bytes` of an entry name, when it should differ.
    listed_bytes: BTreeMap<String, u64>,
    /// Spaces after the manifest's JSON, inside the signed bytes.
    manifest_padding: usize,
}

fn draft() -> Draft {
    Draft {
        format: "simi-sortie-archive".to_owned(),
        version: 1,
        sorties: vec![DraftSortie {
            device: FIXTURE_DEVICE.to_owned(),
            sortie: FIXTURE_SORTIE.to_owned(),
            generation: FIXTURE_GENERATION,
            files: fixture_files()
                .into_iter()
                .map(|(path, role, bytes)| (path.to_owned(), role.to_owned(), bytes.to_vec()))
                .collect(),
            listed_bytes: BTreeMap::new(),
            listed_sha256: BTreeMap::new(),
        }],
        manifest_sorties: None,
        extra: Vec::new(),
        unlisted: Vec::new(),
        missing: Vec::new(),
        listed_bytes: BTreeMap::new(),
        manifest_padding: 0,
    }
}

impl Draft {
    fn sortie(&mut self) -> &mut DraftSortie {
        &mut self.sorties[0]
    }

    fn manifest_bytes(&self, key: &Key) -> Vec<u8> {
        let mut listed: Vec<Entry> = self.sorties.iter().flat_map(DraftSortie::entries).collect();
        listed.extend(self.extra.iter().cloned());
        let mut entries: Vec<Value> = listed
            .iter()
            .map(|entry| {
                let size = match self.listed_bytes.get(&entry.name) {
                    Some(bytes) => *bytes,
                    None => self
                        .sorties
                        .iter()
                        .find_map(|sortie| {
                            entry
                                .name
                                .strip_prefix(&format!("{}files/", sortie.prefix()))
                                .and_then(|path| sortie.listed_bytes.get(path).copied())
                        })
                        .unwrap_or(entry.bytes.len() as u64),
                };
                let sha = self
                    .sorties
                    .iter()
                    .find_map(|sortie| {
                        entry
                            .name
                            .strip_prefix(&format!("{}files/", sortie.prefix()))
                            .and_then(|path| sortie.listed_sha256.get(path).cloned())
                    })
                    .unwrap_or_else(|| sha_hex(&entry.bytes));
                json!({"name": entry.name, "sha256": sha, "bytes": size})
            })
            .collect();
        for name in &self.missing {
            entries.push(json!({"name": name, "sha256": sha_hex(b"missing"), "bytes": 7}));
        }
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        let sorties = self.manifest_sorties.clone().unwrap_or_else(|| {
            Value::Array(
                self.sorties
                    .iter()
                    .map(|sortie| {
                        json!({
                            "device_id": sortie.device,
                            "sortie_id": sortie.sortie,
                            "generation": sortie.generation,
                        })
                    })
                    .collect(),
            )
        });
        let manifest = json!({
            "format": self.format,
            "version": self.version,
            "export_id": EXPORT_ID,
            "created_at_ms": CREATED_AT_MS,
            "exporter": {"gcs_id": key.identity.gcs_id(), "software_version": "hand-built"},
            "media": {"photos": true, "video": false},
            "sorties": sorties,
            "entries": entries,
        });
        let mut bytes = serde_json::to_vec(&manifest).unwrap();
        bytes.extend(std::iter::repeat_n(b' ', self.manifest_padding));
        bytes
    }

    fn build(&self, key: &Key) -> Vec<u8> {
        let manifest = self.manifest_bytes(key);
        let signature = key.signing.sign(&[DOMAIN, manifest.as_slice()].concat());
        let signature = serde_json::to_vec(&json!({
            "format": "simi-sortie-archive-signature",
            "version": 1,
            "signer": {"certificate": b64(&key.certificate)},
            "signature": b64(&signature.to_bytes()),
        }))
        .unwrap();
        let mut entries = vec![
            file_entry("manifest.json", &manifest),
            file_entry("signature.json", &signature),
        ];
        let mut rest: Vec<Entry> = self.sorties.iter().flat_map(DraftSortie::entries).collect();
        rest.extend(self.extra.iter().cloned());
        rest.extend(self.unlisted.iter().cloned());
        rest.retain(|entry| !self.missing.contains(&entry.name));
        rest.sort_by(|a, b| a.name.cmp(&b.name));
        entries.extend(rest);
        zip_entries(&entries)
    }
}

fn zip_entries(entries: &[Entry]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for entry in entries {
        let options = SimpleFileOptions::default().last_modified_time(DateTime::DEFAULT);
        match entry.kind {
            EntryKind::File(method) => {
                zip.start_file(entry.name.as_str(), options.compression_method(method))
                    .unwrap();
                zip.write_all(&entry.bytes).unwrap();
            }
            EntryKind::Symlink => zip
                .add_symlink(entry.name.as_str(), "../../../../etc/passwd", options)
                .unwrap(),
            EntryKind::Directory => zip.add_directory(entry.name.as_str(), options).unwrap(),
        }
    }
    zip.finish().unwrap().into_inner()
}

/// Where each header of the entry `name` starts: its local file header and its central directory
/// header. Small archives only, so no ZIP64 fields.
fn headers(zip: &[u8], name: &str) -> (usize, usize) {
    let find = |signature: [u8; 4], name_at: usize, length_at: usize| {
        (0..zip.len().saturating_sub(name_at))
            .find(|&at| {
                zip[at..at + 4] == signature && {
                    let length = usize::from(u16::from_le_bytes([
                        zip[at + length_at],
                        zip[at + length_at + 1],
                    ]));
                    zip.get(at + name_at..at + name_at + length) == Some(name.as_bytes())
                }
            })
            .unwrap_or_else(|| panic!("a header of {name}"))
    };
    (
        find([0x50, 0x4b, 0x03, 0x04], 30, 26),
        find([0x50, 0x4b, 0x01, 0x02], 46, 28),
    )
}

fn patch_u16(zip: &mut [u8], at: usize, value: u16) {
    zip[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn patch_u32(zip: &mut [u8], at: usize, value: u32) {
    zip[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Sets the "encrypted" flag of the entry in both headers.
fn mark_encrypted(zip: &mut [u8], name: &str) {
    let (local, central) = headers(zip, name);
    zip[local + 6] |= 1;
    zip[central + 8] |= 1;
}

fn set_method(zip: &mut [u8], name: &str, method: u16) {
    let (local, central) = headers(zip, name);
    patch_u16(zip, local + 8, method);
    patch_u16(zip, central + 10, method);
}

fn set_uncompressed_size(zip: &mut [u8], name: &str, size: u32) {
    let (local, central) = headers(zip, name);
    patch_u32(zip, local + 22, size);
    patch_u32(zip, central + 24, size);
}

fn rename_entry(zip: &mut [u8], from: &str, to: &str) {
    assert_eq!(from.len(), to.len());
    let (local, central) = headers(zip, from);
    zip[local + 30..local + 30 + to.len()].copy_from_slice(to.as_bytes());
    zip[central + 46..central + 46 + to.len()].copy_from_slice(to.as_bytes());
}

struct Opened {
    manifest: ArchiveManifest,
    sorties: Vec<SortieJson>,
    entries: BTreeMap<String, Vec<u8>>,
}

/// Opens the archive and extracts every manifest entry, as an importer verifies one.
fn open_all(bytes: &[u8]) -> Result<Opened, ArchiveError> {
    let mut verified = archive::open(Cursor::new(bytes.to_vec()))?;
    let names: Vec<String> = verified
        .manifest
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect();
    let mut entries = BTreeMap::new();
    for name in names {
        let mut out = Vec::new();
        verified.extract(&name, &mut out)?;
        entries.insert(name, out);
    }
    Ok(Opened {
        manifest: verified.manifest,
        sorties: verified.sorties,
        entries,
    })
}

fn opens(label: &str, bytes: &[u8]) -> Opened {
    open_all(bytes).unwrap_or_else(|error| panic!("{label}: refused with {error:?}"))
}

fn first_error(bytes: &[u8]) -> Option<ArchiveError> {
    open_all(bytes).err()
}

fn fixture_key() -> Key {
    Key::from_seed(fixture_seed())
}

#[test]
fn a_tampered_archive_is_refused() {
    let key = fixture_key();
    let good = draft().build(&key);
    let original = opens("the untouched archive", &good);
    let photo = format!("{FIXTURE_PREFIX}files/photos/0001.jpg");
    let sortie_json = format!("{FIXTURE_PREFIX}sortie.json");

    let mut changed_file: Vec<Entry> = Vec::new();
    for entry in ZipEntries::of(&good) {
        let mut entry = entry;
        if entry.name == photo {
            entry.bytes[3] ^= 0x01;
        }
        changed_file.push(entry);
    }
    assert_eq!(
        first_error(&zip_entries(&changed_file)),
        Some(ArchiveError::EntryCorrupt {
            name: photo.clone()
        }),
        "one byte of a file entry changed under the signed manifest"
    );

    let mut changed_sortie: Vec<Entry> = Vec::new();
    for entry in ZipEntries::of(&good) {
        let mut entry = entry;
        if entry.name == sortie_json {
            let text = String::from_utf8(entry.bytes).unwrap();
            let changed = text.replacen("1765188900000", "1765188900001", 1);
            assert_ne!(text, changed);
            entry.bytes = changed.into_bytes();
        }
        changed_sortie.push(entry);
    }
    assert_eq!(
        first_error(&zip_entries(&changed_sortie)),
        Some(ArchiveError::EntryCorrupt { name: sortie_json }),
        "one digit of sortie.json changed, still valid JSON"
    );

    let mut changed_manifest: Vec<Entry> = Vec::new();
    for entry in ZipEntries::of(&good) {
        let mut entry = entry;
        if entry.name == "manifest.json" {
            let text = String::from_utf8(entry.bytes).unwrap();
            let changed = text.replacen("1765200000000", "1765200000001", 1);
            assert_ne!(text, changed);
            entry.bytes = changed.into_bytes();
        }
        changed_manifest.push(entry);
    }
    assert_eq!(
        first_error(&zip_entries(&changed_manifest)),
        Some(ArchiveError::SignatureInvalid),
        "one byte of manifest.json changed"
    );

    let mut changed_signature: Vec<Entry> = Vec::new();
    for entry in ZipEntries::of(&good) {
        let mut entry = entry;
        if entry.name == "signature.json" {
            let mut signature: Value = serde_json::from_slice(&entry.bytes).unwrap();
            let mut raw = URL_SAFE_NO_PAD
                .decode(signature["signature"].as_str().unwrap())
                .unwrap();
            raw[17] ^= 0x01;
            signature["signature"] = json!(b64(&raw));
            entry.bytes = serde_json::to_vec(&signature).unwrap();
        }
        changed_signature.push(entry);
    }
    assert_eq!(
        first_error(&zip_entries(&changed_signature)),
        Some(ArchiveError::SignatureInvalid),
        "one byte of the signature changed"
    );

    // Any one byte of the file flipped: refused, or every entry reads as it was signed.
    for at in 0..good.len() {
        let mut flipped = good.clone();
        flipped[at] ^= 0x5a;
        if let Ok(read) = open_all(&flipped) {
            assert!(
                read.manifest == original.manifest
                    && read.sorties == original.sorties
                    && read.entries == original.entries,
                "byte {at} flipped was accepted with other content"
            );
        }
    }
}

/// The entries of a ZIP as plain files, to rebuild it with one changed.
struct ZipEntries;

impl ZipEntries {
    fn of(bytes: &[u8]) -> Vec<Entry> {
        let mut zip = ZipArchive::new(Cursor::new(bytes.to_vec())).unwrap();
        (0..zip.len())
            .map(|at| {
                let mut entry = zip.by_index(at).unwrap();
                let mut content = Vec::new();
                entry.read_to_end(&mut content).unwrap();
                Entry {
                    name: entry_name(&entry),
                    bytes: content,
                    kind: EntryKind::File(entry.compression()),
                }
            })
            .collect()
    }
}

#[test]
fn unknown_versions_are_refused() {
    let key = fixture_key();
    opens("version 1", &draft().build(&key));

    let mut newer = draft();
    newer.version = 2;
    assert_eq!(
        archive::open(Cursor::new(newer.build(&key))).err(),
        Some(ArchiveError::UnsupportedVersion { version: 2, max: 1 })
    );

    let mut other = draft();
    other.format = "simi-world".to_owned();
    assert_eq!(
        archive::open(Cursor::new(other.build(&key))).err(),
        Some(ArchiveError::NotThisFormat)
    );
}

fn assert_invalid(label: &str, bytes: &[u8]) {
    match archive::open(Cursor::new(bytes.to_vec())) {
        Err(ArchiveError::Invalid { .. }) => {}
        Err(other) => panic!("{label}: refused with {other:?}, not as invalid"),
        Ok(_) => panic!("{label}: accepted"),
    }
}

#[test]
fn hostile_entry_names_and_kinds_are_refused() {
    let key = fixture_key();
    opens("the base archive", &draft().build(&key));
    let prefix = FIXTURE_PREFIX;

    for name in [
        "../x".to_owned(),
        "/abs".to_owned(),
        "C:/x".to_owned(),
        format!("{prefix}files/../../../../x"),
        format!("{prefix}x"),
    ] {
        let mut hostile = draft();
        hostile.extra.push(file_entry(&name, b"x"));
        assert_invalid(&format!("listed entry {name:?}"), &hostile.build(&key));
    }

    for path in ["a\\b", "CON", "photos/CON", "photos/0001.jpg."] {
        let mut hostile = draft();
        hostile
            .sortie()
            .files
            .push((path.to_owned(), "capture".to_owned(), b"x".to_vec()));
        assert_invalid(&format!("file path {path:?}"), &hostile.build(&key));
    }

    let mut unlisted = draft();
    unlisted
        .unlisted
        .push(file_entry(&format!("{prefix}files/photos/0002.jpg"), b"x"));
    assert_invalid("an entry the manifest does not list", &unlisted.build(&key));

    let mut missing = draft();
    missing
        .missing
        .push(format!("{prefix}files/photos/0001.jpg"));
    assert_invalid("a listed entry not in the ZIP", &missing.build(&key));

    let mut twice = draft();
    twice
        .unlisted
        .push(file_entry(&format!("{prefix}files/eventz.jsonl"), EVENTS));
    let mut twice = twice.build(&key);
    rename_entry(
        &mut twice,
        &format!("{prefix}files/eventz.jsonl"),
        &format!("{prefix}files/events.jsonl"),
    );
    assert_invalid("one entry name twice in the ZIP", &twice);

    let mut folded = draft();
    folded.sortie().files.push((
        "Photos/0001.jpg".to_owned(),
        "capture".to_owned(),
        PHOTO.to_vec(),
    ));
    assert_invalid("two names that fold to one", &folded.build(&key));

    let mut symlink = draft();
    symlink.extra.push(Entry {
        name: format!("{prefix}files/photos/link.jpg"),
        bytes: Vec::new(),
        kind: EntryKind::Symlink,
    });
    assert_invalid("a symlink entry", &symlink.build(&key));

    let mut directory = draft();
    directory.unlisted.push(Entry {
        name: format!("{prefix}files/photos/"),
        bytes: Vec::new(),
        kind: EntryKind::Directory,
    });
    assert_invalid("a directory entry", &directory.build(&key));

    let photo = format!("{prefix}files/photos/0001.jpg");
    let mut encrypted = draft().build(&key);
    mark_encrypted(&mut encrypted, &photo);
    assert_invalid("an encrypted entry", &encrypted);

    let mut bzip2 = draft().build(&key);
    set_method(&mut bzip2, &photo, 12);
    assert_invalid("an entry neither Stored nor Deflate", &bzip2);

    for sortie in [
        "flight_one",
        "A1B2C3D4-0000-4000-8000-000000000001",
        "3-20261208t101500z",
    ] {
        let mut odd = draft();
        odd.sortie().sortie = sortie.to_owned();
        assert_invalid(&format!("sortie id {sortie:?}"), &odd.build(&key));
    }

    let mut device = draft();
    device.sortie().device = "DX-0123456789ABCDEF".to_owned();
    assert_invalid("a device id in another spelling", &device.build(&key));

    let mut repeated = draft();
    let key_ref = json!({
        "device_id": FIXTURE_DEVICE,
        "sortie_id": FIXTURE_SORTIE,
        "generation": FIXTURE_GENERATION,
    });
    repeated.manifest_sorties = Some(json!([key_ref, key_ref]));
    assert_invalid("one key twice in manifest.sorties", &repeated.build(&key));
}

/// Counts what an extraction writes.
#[derive(Default)]
struct Counting(u64, Vec<u8>);

impl Write for Counting {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len() as u64;
        self.1.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Opens the archive and extracts `name`. The count is what reached the writer.
fn extract_one(bytes: &[u8], name: &str) -> (Result<(), ArchiveError>, Counting) {
    let mut out = Counting::default();
    let result = archive::open(Cursor::new(bytes.to_vec()))
        .and_then(|mut verified| verified.extract(name, &mut out).map(|_| ()));
    (result, out)
}

#[test]
fn bombs_stop_at_the_signed_size() {
    let key = fixture_key();
    opens("the base archive", &draft().build(&key));
    const SIGNED: u64 = 10;
    let inflated = vec![b'a'; 1 << 20];
    let path = "channels/big.jsonl";
    let name = format!("{FIXTURE_PREFIX}files/{path}");
    let bomb = || {
        let mut bomb = draft();
        let sortie = bomb.sortie();
        sortie
            .files
            .push((path.to_owned(), "channel".to_owned(), inflated.clone()));
        sortie.listed_bytes.insert(path.to_owned(), SIGNED);
        sortie
            .listed_sha256
            .insert(path.to_owned(), sha_hex(&inflated[..10]));
        bomb
    };

    let (result, out) = extract_one(&bomb().build(&key), &name);
    assert_eq!(
        result,
        Err(ArchiveError::Invalid {
            reason: InvalidReason::SizeMismatch
        }),
        "an entry that holds more than its signed size"
    );
    assert!(
        out.0 <= SIGNED + 1,
        "extraction stopped at the signed size + 1, wrote {}",
        out.0
    );

    let mut lying = bomb().build(&key);
    set_uncompressed_size(&mut lying, &name, u32::try_from(SIGNED).unwrap());
    let (result, out) = extract_one(&lying, &name);
    assert!(
        out.0 <= SIGNED + 1,
        "a ZIP header that lies about the size: extraction stopped at the signed size + 1, wrote {}",
        out.0
    );
    if result.is_ok() {
        assert_eq!(
            out.1,
            inflated[..10].to_vec(),
            "accepted only the signed bytes"
        );
    }

    let mut huge = draft();
    huge.listed_bytes.insert(
        format!("{FIXTURE_PREFIX}files/photos/0001.jpg"),
        MAX_TOTAL_BYTES,
    );
    assert_eq!(
        archive::open(Cursor::new(huge.build(&key))).err(),
        Some(ArchiveError::Invalid {
            reason: InvalidReason::TooLarge
        }),
        "signed entry sizes over 512 GiB in total"
    );

    let mut long_manifest = draft();
    long_manifest.manifest_padding = usize::try_from(MAX_JSON_BYTES).unwrap() + 1;
    assert_eq!(
        archive::open(Cursor::new(long_manifest.build(&key))).err(),
        Some(ArchiveError::Invalid {
            reason: InvalidReason::TooLarge
        }),
        "a manifest.json over 16 MiB"
    );

    let mut many = draft();
    let sorties: Vec<Value> = (0..=MAX_SORTIES)
        .map(|at| {
            json!({
                "device_id": FIXTURE_DEVICE,
                "sortie_id": format!("3-20261208T{:06}Z", at),
                "generation": 1,
            })
        })
        .collect();
    many.manifest_sorties = Some(Value::Array(sorties));
    assert_eq!(
        archive::open(Cursor::new(many.build(&key))).err(),
        Some(ArchiveError::Invalid {
            reason: InvalidReason::TooLarge
        }),
        "more than 200 sorties"
    );
}
