//! Files built to hurt the parser: truncated, lying about lengths, nested
//! deep, or inflating far past what they declare. Each is refused cleanly.

use std::io::{Cursor, Write};

use base64::Engine as _;
use model_api::package;
use zip::write::SimpleFileOptions;

fn fixture_input(id: &str) -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/fixtures/models/registration_checks.json"
    );
    let fixture: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap();
    base64::engine::general_purpose::STANDARD
        .decode(case["input_b64"].as_str().unwrap())
        .unwrap()
}

fn reason(result: Result<impl Sized, model_api::Rejected>) -> String {
    match result {
        Ok(_) => "accepted".to_owned(),
        Err(rejected) => rejected.reason,
    }
}

fn read(package: &[u8]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.dxmodel");
    std::fs::write(&path, package).unwrap();
    reason(package::read_package(&path, &dir.path().join("staging")))
}

fn build(entries: &[(&str, &[u8])], method: zip::CompressionMethod) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        zip.start_file(
            *name,
            SimpleFileOptions::default().compression_method(method),
        )
        .unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

/// Rewrites the uncompressed size `name` declares, in both its local header
/// and its central directory record.
fn declare_size(zip: &mut [u8], name: &str, size: u32) {
    let mut patched = 0;
    for at in 0..zip.len().saturating_sub(46) {
        let (name_len_at, name_at, size_at) = match &zip[at..at + 4] {
            b"PK\x03\x04" => (26, 30, 22),
            b"PK\x01\x02" => (28, 46, 24),
            _ => continue,
        };
        let len = u16::from_le_bytes([zip[at + name_len_at], zip[at + name_len_at + 1]]) as usize;
        if zip.get(at + name_at..at + name_at + len) == Some(name.as_bytes()) {
            zip[at + size_at..at + size_at + 4].copy_from_slice(&size.to_le_bytes());
            patched += 1;
        }
    }
    assert_eq!(patched, 2, "{name} has a local header and a central record");
}

fn model() -> Vec<u8> {
    fixture_input("draft_rfdetr")
}

/// The manifest and labels of a package the old GCS accepted.
fn sidecars() -> (Vec<u8>, Vec<u8>) {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(fixture_input("dxmodel_rfdetr_valid"))).unwrap();
    let mut take = |name: &str| {
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_name(name).unwrap(), &mut data).unwrap();
        data
    };
    (take(package::MANIFEST_FILE), take(package::LABELS_FILE))
}

#[test]
fn truncated_packages_are_refused() {
    let package = fixture_input("dxmodel_rfdetr_valid");
    assert_eq!(read(&package), "accepted");
    for cut in (0..package.len()).step_by(37) {
        assert_ne!(read(&package[..cut]), "accepted", "cut at {cut}");
    }
    // The tail kept, a stretch of the middle gone.
    let mut holed = package[..200].to_vec();
    holed.extend_from_slice(&package[400..]);
    assert_ne!(read(&holed), "accepted");
}

#[test]
fn truncated_models_are_refused() {
    let model = model();
    assert_eq!(reason(model_api::inspect_onnx(&model)), "accepted");
    let mut accepted = 0;
    for cut in 0..model.len() {
        if model_api::inspect_onnx(&model[..cut]).is_ok() {
            accepted += 1;
        }
    }
    // A cut on a field boundary can leave a smaller valid model; a cut
    // inside the graph never does.
    assert_ne!(
        reason(model_api::inspect_onnx(&model[..model.len() / 2])),
        "accepted"
    );
    assert!(accepted < model.len() / 10, "{accepted} prefixes accepted");
}

fn varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn field(number: u64, payload: &[u8], out: &mut Vec<u8>) {
    varint(number << 3 | 2, out);
    varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

/// `ir_version` 8 and opset 17, then `graph`.
fn model_with_graph(graph: &[u8]) -> Vec<u8> {
    let mut out = vec![0x08, 0x08];
    let mut opset = Vec::new();
    opset.extend_from_slice(&[0x10, 17]);
    field(8, &opset, &mut out);
    field(7, graph, &mut out);
    out
}

#[test]
fn huge_declared_lengths_are_refused() {
    let mut graph_too_long = vec![0x08, 0x08, 0x3a];
    varint(u64::MAX >> 1, &mut graph_too_long);
    graph_too_long.extend_from_slice(&[0; 16]);
    assert_eq!(reason(model_api::inspect_onnx(&graph_too_long)), "not_onnx");

    let mut node_too_long = vec![0x0a];
    varint(1 << 40, &mut node_too_long);
    assert_eq!(
        reason(model_api::inspect_onnx(&model_with_graph(&node_too_long))),
        "not_onnx"
    );

    let overlong_varint = [
        0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01,
    ];
    assert_eq!(
        reason(model_api::inspect_onnx(&overlong_varint)),
        "not_onnx"
    );

    let mut many_dims = Vec::new();
    for _ in 0..100 {
        field(1, &[0x08, 0x01], &mut many_dims);
    }
    let mut tensor = Vec::new();
    tensor.extend_from_slice(&[0x08, 0x01]);
    field(2, &many_dims, &mut tensor);
    let mut kind = Vec::new();
    field(1, &tensor, &mut kind);
    let mut input = Vec::new();
    field(1, b"x", &mut input);
    field(2, &kind, &mut input);
    let mut graph = Vec::new();
    field(11, &input, &mut graph);
    assert_eq!(
        reason(model_api::inspect_onnx(&model_with_graph(&graph))),
        "onnx_too_large"
    );
}

#[test]
fn deeply_nested_subgraphs_do_not_recurse() {
    // Each level is `graph { node { op_type "If", attribute { name, g: <inner> } } }`.
    // The levels' heads are built inside out, then joined outside in.
    let mut heads = Vec::new();
    let mut inner_len = 0usize;
    for _ in 0..100_000 {
        let mut attribute = Vec::new();
        field(1, b"then_branch", &mut attribute);
        attribute.push(0x32);
        varint(inner_len as u64, &mut attribute);
        let attribute_len = attribute.len() + inner_len;
        let mut node = vec![0x22, 2, b'I', b'f', 0x2a];
        varint(attribute_len as u64, &mut node);
        let node_len = node.len() + attribute_len;
        let mut head = vec![0x0a];
        varint(node_len as u64, &mut head);
        head.extend_from_slice(&node);
        head.extend_from_slice(&attribute);
        inner_len += head.len();
        heads.push(head);
    }
    let graph: Vec<u8> = heads.into_iter().rev().flatten().collect();
    assert_eq!(graph.len(), inner_len);
    let inspection = model_api::inspect_onnx(&model_with_graph(&graph)).unwrap();
    assert_eq!(inspection.node_count, 1);
}

#[test]
fn deeply_nested_manifests_are_refused() {
    let deep = "[".repeat(100_000).into_bytes();
    let package = build(
        &[
            (package::MODEL_FILE, &model()),
            (package::MANIFEST_FILE, &deep),
            (package::LABELS_FILE, b"cat\n"),
        ],
        zip::CompressionMethod::Stored,
    );
    assert_eq!(read(&package), "invalid_json");
}

#[test]
fn an_entry_inflating_past_its_declared_size_is_refused() {
    let zeros = vec![0u8; 64 * 1024 * 1024];
    let (manifest, labels) = sidecars();
    let mut bomb = build(
        &[
            (package::MODEL_FILE, &zeros),
            (package::MANIFEST_FILE, &manifest),
            (package::LABELS_FILE, &labels),
        ],
        zip::CompressionMethod::Deflated,
    );
    assert!(bomb.len() < 1024 * 1024, "zeros deflate small");
    declare_size(&mut bomb, package::MODEL_FILE, 1000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bomb.dxmodel");
    std::fs::write(&path, &bomb).unwrap();
    let staging = dir.path().join("staging");
    assert_eq!(
        reason(package::read_package(&path, &staging)),
        "corrupt_entry"
    );
    let unpacked = std::fs::metadata(staging.join(package::MODEL_FILE)).map_or(0, |m| m.len());
    assert!(unpacked <= 1001, "{unpacked} bytes unpacked for 1000 declared");
}

#[test]
fn huge_declared_sizes_are_refused_before_inflating() {
    let (manifest, labels) = sidecars();
    let mut big_model = build(
        &[
            (package::MODEL_FILE, &model()),
            (package::MANIFEST_FILE, &manifest),
            (package::LABELS_FILE, &labels),
        ],
        zip::CompressionMethod::Deflated,
    );
    let mut big_labels = big_model.clone();
    declare_size(&mut big_model, package::MODEL_FILE, u32::MAX);
    declare_size(&mut big_labels, package::LABELS_FILE, 2 * 1024 * 1024);
    assert_eq!(read(&big_model), "too_large");
    assert_eq!(read(&big_labels), "entry_too_large");
}

/// One stored entry, with every header field a test may want to bend.
#[derive(Clone)]
struct Raw {
    name: Vec<u8>,
    local_name: Option<Vec<u8>>,
    data: Vec<u8>,
    flags: u16,
    method: u16,
    local_method: Option<u16>,
    made_by: u16,
    external_attr: u32,
    central_extra: Vec<u8>,
    declared_size: Option<u32>,
    crc: Option<u32>,
    local_crc: Option<u32>,
}

impl Raw {
    fn new(name: &str, data: &[u8]) -> Raw {
        Raw {
            name: name.as_bytes().to_vec(),
            local_name: None,
            data: data.to_vec(),
            flags: 0,
            method: 0,
            local_method: None,
            made_by: 3 << 8 | 20,
            external_attr: 0o100_644 << 16,
            central_extra: Vec::new(),
            declared_size: None,
            crc: None,
            local_crc: None,
        }
    }
}

fn raw_zip(entries: &[Raw]) -> Vec<u8> {
    let u16le = |v: u16| v.to_le_bytes();
    let u32le = |v: u32| v.to_le_bytes();
    let mut out = Vec::new();
    let mut central = Vec::new();
    for entry in entries {
        let crc = entry.crc.unwrap_or_else(|| crc32(&entry.data));
        let compressed = entry.data.len() as u32;
        let size = entry.declared_size.unwrap_or(compressed);
        let local_name = entry.local_name.as_ref().unwrap_or(&entry.name);
        let offset = out.len() as u32;
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&u16le(20));
        out.extend_from_slice(&u16le(entry.flags));
        out.extend_from_slice(&u16le(entry.local_method.unwrap_or(entry.method)));
        out.extend_from_slice(&[0, 0, 0x21, 0]);
        out.extend_from_slice(&u32le(entry.local_crc.unwrap_or(crc)));
        out.extend_from_slice(&u32le(compressed));
        out.extend_from_slice(&u32le(size));
        out.extend_from_slice(&u16le(local_name.len() as u16));
        out.extend_from_slice(&u16le(0));
        out.extend_from_slice(local_name);
        out.extend_from_slice(&entry.data);

        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&u16le(entry.made_by));
        central.extend_from_slice(&u16le(20));
        central.extend_from_slice(&u16le(entry.flags));
        central.extend_from_slice(&u16le(entry.method));
        central.extend_from_slice(&[0, 0, 0x21, 0]);
        central.extend_from_slice(&u32le(crc));
        central.extend_from_slice(&u32le(compressed));
        central.extend_from_slice(&u32le(size));
        central.extend_from_slice(&u16le(entry.name.len() as u16));
        central.extend_from_slice(&u16le(entry.central_extra.len() as u16));
        central.extend_from_slice(&[0; 6]);
        central.extend_from_slice(&u32le(entry.external_attr));
        central.extend_from_slice(&u32le(offset));
        central.extend_from_slice(&entry.name);
        central.extend_from_slice(&entry.central_extra);
    }
    let central_at = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&u16le(entries.len() as u16));
    out.extend_from_slice(&u16le(entries.len() as u16));
    out.extend_from_slice(&u32le(central.len() as u32));
    out.extend_from_slice(&u32le(central_at));
    out.extend_from_slice(&u16le(0));
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                crc >> 1 ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn valid_raw() -> Vec<Raw> {
    let (manifest, labels) = sidecars();
    vec![
        Raw::new(package::MODEL_FILE, &model()),
        Raw::new(package::MANIFEST_FILE, &manifest),
        Raw::new(package::LABELS_FILE, &labels),
    ]
}

/// The valid package with `change` applied to its labels entry.
fn labels_with(change: impl FnOnce(&mut Raw)) -> Vec<u8> {
    let mut entries = valid_raw();
    change(&mut entries[2]);
    raw_zip(&entries)
}

#[test]
fn the_raw_builder_makes_a_package_the_reader_accepts() {
    assert_eq!(read(&raw_zip(&valid_raw())), "accepted");
}

#[test]
fn data_before_the_zip_and_an_archive_comment_are_skipped() {
    let mut prefixed = b"MZ self-extractor stub".to_vec();
    prefixed.extend_from_slice(&raw_zip(&valid_raw()));
    assert_eq!(read(&prefixed), "accepted");

    let mut commented = raw_zip(&valid_raw());
    let len = commented.len();
    commented[len - 2..].copy_from_slice(&5u16.to_le_bytes());
    commented.extend_from_slice(b"hello");
    assert_eq!(read(&commented), "accepted");
}

#[test]
fn exact_and_case_folded_duplicate_names_are_refused() {
    let mut exact = valid_raw();
    exact.push(exact[2].clone());
    assert_eq!(read(&raw_zip(&exact)), "duplicate_entry");

    let mut upper = valid_raw();
    upper.push(Raw::new("LABELS.TXT", b"x\n"));
    assert_eq!(read(&raw_zip(&upper)), "duplicate_entry");

    // `str.casefold` folds ß to ss; lowercasing does not.
    let mut folded = valid_raw();
    for name in ["test/STRASSE.json", "test/stra\u{df}e.json"] {
        folded.push(Raw {
            flags: 1 << 11,
            ..Raw::new(name, b"{}")
        });
    }
    assert_eq!(read(&raw_zip(&folded)), "duplicate_entry");
}

#[test]
fn encrypted_entries_are_refused() {
    assert_eq!(read(&labels_with(|e| e.flags |= 1)), "encrypted_entry");
}

#[test]
fn symlinks_are_refused_whatever_host_made_them() {
    let link = 0o120_777 << 16;
    let unix = labels_with(|e| e.external_attr = link);
    let dos = labels_with(|e| {
        e.made_by = 20;
        e.external_attr = link;
    });
    let reparse_point = labels_with(|e| {
        e.made_by = 10 << 8 | 20;
        e.external_attr = 0x420;
    });
    for package in [unix, dos, reparse_point] {
        assert_eq!(read(&package), "symlink_entry");
    }
    let dos_file = labels_with(|e| {
        e.made_by = 20;
        e.external_attr = 0x20;
    });
    assert_eq!(read(&dos_file), "accepted");
}

#[test]
fn a_unicode_path_field_never_renames_an_entry() {
    // Python 3.12 would read this entry as `evil.txt`.
    let mut field = vec![0x75, 0x70, 13, 0, 1];
    field.extend_from_slice(&crc32(package::LABELS_FILE.as_bytes()).to_le_bytes());
    field.extend_from_slice(b"evil.txt");
    let renamed = labels_with(|e| e.central_extra = field);
    assert_eq!(read(&renamed), "invalid_entry_name");
}

#[test]
fn a_local_header_must_agree_with_the_central_directory() {
    let other_name = labels_with(|e| e.local_name = Some(b"labels.tx_".to_vec()));
    let other_crc = labels_with(|e| e.local_crc = Some(0));
    let other_method = labels_with(|e| e.local_method = Some(8));
    for package in [other_name, other_crc, other_method] {
        assert_eq!(read(&package), "corrupt_entry");
    }
}

#[test]
fn an_entry_must_yield_exactly_its_declared_size() {
    for skew in [-1i64, 1] {
        let package = labels_with(|e| e.declared_size = Some((e.data.len() as i64 + skew) as u32));
        assert_eq!(read(&package), "corrupt_entry", "declared {skew:+} bytes");
    }
    let wrong_crc = labels_with(|e| e.crc = Some(crc32(&e.data) ^ 1));
    assert_eq!(read(&wrong_crc), "corrupt_entry");
}

#[test]
fn only_stored_and_deflated_entries_are_read() {
    for method in [12, 14, 99] {
        assert_eq!(read(&labels_with(|e| e.method = method)), "corrupt_entry");
    }
}

#[test]
fn too_many_entries_are_refused() {
    let names: Vec<String> = (0..100).map(|i| format!("test/{i}.json")).collect();
    let mut entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"{}"[..])).collect();
    let model = model();
    entries.push((package::MODEL_FILE, &model));
    let (manifest, labels) = sidecars();
    entries.push((package::MANIFEST_FILE, &manifest));
    entries.push((package::LABELS_FILE, &labels));
    assert_eq!(
        read(&build(&entries, zip::CompressionMethod::Stored)),
        "too_many_entries"
    );
}
