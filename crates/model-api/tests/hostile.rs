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
    assert_eq!(read(&bomb), "corrupt_entry");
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
