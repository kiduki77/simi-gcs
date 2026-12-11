//! `/api/fleet/v1/models` over HTTP.

mod support;

use std::io::Write as _;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use fleet_models::{Config, FleetModels};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const BOUNDARY: &str = "simi-test-boundary";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";

/// `x-test-actor: admin` or `operator` is a logged-in user of that role.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: 1,
                username: name.to_owned(),
                role: if name == ADMIN {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Server {
    router: Router,
    store: Store,
    dir: TempDir,
}

impl Server {
    fn files(&self, sub: &str) -> Vec<String> {
        let mut names: Vec<String> =
            std::fs::read_dir(self.dir.path().join("model-artifacts").join(sub))
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
        names.sort();
        names
    }

    async fn audit_kinds(&self) -> Vec<(String, String)> {
        self.store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT kind, result FROM audit_events ORDER BY id")?;
                let rows = statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }
}

async fn server(max_upload_bytes: u64) -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_models::MIGRATIONS])
        .await
        .unwrap();
    let config = Config {
        artifacts: dir.path().join("model-artifacts"),
        max_upload_bytes,
    };
    let models = FleetModels::open(store.clone(), config, support::idle_ports())
        .await
        .unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, models.routes())
        .into_parts();
    Server { router, store, dir }
}

fn text_part(name: &str, value: &str) -> Vec<u8> {
    format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
        .into_bytes()
}

fn multipart(filename: &str, data: &[u8], fields: &[(&str, &str)]) -> Vec<u8> {
    let mut body: Vec<u8> = fields
        .iter()
        .flat_map(|(name, value)| text_part(name, value))
        .collect();
    body.extend(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes(),
    );
    body.extend_from_slice(data);
    body.extend(format!("\r\n--{BOUNDARY}--\r\n").into_bytes());
    body
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn request(method: Method, path: &str, actor: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(format!("{PREFIX}{path}"))
        .header(header::HOST, "localhost")
        .header("x-test-actor", actor)
}

async fn upload_as(
    server: &Server,
    actor: &str,
    filename: &str,
    data: &[u8],
    fields: &[(&str, &str)],
) -> (StatusCode, Value) {
    let request = request(Method::POST, "/models", actor)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(multipart(filename, data, fields)))
        .unwrap();
    send(&server.router, request).await
}

async fn upload(server: &Server, filename: &str, data: &[u8]) -> (StatusCode, Value) {
    upload_as(server, ADMIN, filename, data, &[]).await
}

async fn list(server: &Server, actor: &str) -> (StatusCode, Value) {
    let request = request(Method::GET, "/models", actor)
        .body(Body::empty())
        .unwrap();
    send(&server.router, request).await
}

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn varint_field(number: u64, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(number << 3, &mut out);
    varint(value, &mut out);
    out
}

fn len_field(number: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint((number << 3) | 2, &mut out);
    varint(data.len() as u64, &mut out);
    out.extend_from_slice(data);
    out
}

/// A `ValueInfoProto` of a float tensor. A dim is a number or a name.
fn value_info(name: &str, dims: &[&str]) -> Vec<u8> {
    let shape: Vec<u8> = dims
        .iter()
        .flat_map(|dim| {
            let dim = match dim.parse::<u64>() {
                Ok(value) => varint_field(1, value),
                Err(_) => len_field(2, dim.as_bytes()),
            };
            len_field(1, &dim)
        })
        .collect();
    let tensor = [varint_field(1, 1), len_field(2, &shape)].concat();
    [
        len_field(1, name.as_bytes()),
        len_field(2, &len_field(1, &tensor)),
    ]
    .concat()
}

/// ir 8, opset 17, input `images`, output `boxes`, and an initializer `w`
/// that is also listed as an input.
fn onnx_model() -> Vec<u8> {
    let initializer = [len_field(8, b"w"), len_field(9, &[0u8; 64])].concat();
    let graph = [
        len_field(5, &initializer),
        len_field(11, &value_info("images", &["1", "3", "640", "640"])),
        len_field(11, &value_info("w", &["16"])),
        len_field(12, &value_info("boxes", &["batch", "84", "8400"])),
    ]
    .concat();
    let opset = [len_field(1, b""), varint_field(2, 17)].concat();
    [
        varint_field(1, 8),
        len_field(2, b"pytorch"),
        len_field(7, &graph),
        len_field(8, &opset),
    ]
    .concat()
}

fn dxmodel() -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in [
        (
            "manifest.json",
            br#"{"model_id": "det", "version": "1.2.0"}"#.as_slice(),
        ),
        ("labels.txt", b"person\ncar\n".as_slice()),
        ("model.onnx", onnx_model().as_slice()),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn pad(head: &[u8]) -> Vec<u8> {
    [head, &[0x5a; 32]].concat()
}

#[tokio::test]
async fn each_format_uploads() {
    let server = server(1024 * 1024).await;
    let cases: [(&str, Vec<u8>, &str, bool); 9] = [
        ("det.onnx", onnx_model(), "onnx", true),
        ("det.pt", pad(b"PK\x03\x04"), "pytorch", false),
        ("old.pth", pad(b"\x80\x02"), "pytorch", false),
        ("det.engine", pad(b"ftrt"), "tensorrt", false),
        ("det.plan", pad(b"plan"), "tensorrt", false),
        ("det.tflite", pad(b"\x1c\0\0\0TFL3"), "tflite", false),
        ("det.blob", pad(b"blob"), "openvino_blob", false),
        ("det.dxmodel", dxmodel(), "dxmodel", true),
        ("DET.ONNX", [onnx_model(), vec![0]].concat(), "onnx", true),
    ];
    for (filename, data, format, drone) in &cases {
        let (status, body) = upload(&server, filename, data).await;
        assert_eq!(status, StatusCode::CREATED, "{filename}: {body}");
        assert_eq!(body["format"], *format, "{filename}");
        assert_eq!(body["drone_runtime_supported"], *drone, "{filename}");
        assert_eq!(body["size"], data.len(), "{filename}");
        assert_eq!(body["filename"], *filename);
        assert_eq!(body["uploaded_by"], "user:admin");
        assert_eq!(body["sha256"].as_str().unwrap().len(), 64);
    }
    let (status, listed) = list(&server, OPERATOR).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["models"].as_array().unwrap().len(), cases.len());
    assert_eq!(server.files("blobs").len(), cases.len());
    assert!(server.files("tmp").is_empty());
    let audit = server.audit_kinds().await;
    assert_eq!(audit.len(), cases.len());
    assert!(
        audit
            .iter()
            .all(|(kind, result)| kind == "fleet.models.upload" && result == "accepted")
    );
}

#[tokio::test]
async fn form_fields_are_recorded() {
    let server = server(1024 * 1024).await;
    let fields = [
        ("name", " Person detector "),
        ("version", "1.2.0"),
        ("labels", "person, car\ntruck\n"),
        ("notes", ""),
    ];
    let (status, body) = upload_as(&server, ADMIN, "dir\\det.onnx", &onnx_model(), &fields).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], "Person detector");
    assert_eq!(body["version"], "1.2.0");
    assert_eq!(body["labels"], json!(["person", "car", "truck"]));
    assert_eq!(body["notes"], Value::Null);
    assert_eq!(body["filename"], "det.onnx");
    let request = request(
        Method::GET,
        &format!("/models/{}", body["sha256"].as_str().unwrap()),
        OPERATOR,
    )
    .body(Body::empty())
    .unwrap();
    let (status, fetched) = send(&server.router, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched, body);
}

#[tokio::test]
async fn unknown_extensions_and_wrong_contents_are_refused() {
    let server = server(1024 * 1024).await;
    let (status, body) = upload(&server, "model.zip", &pad(b"PK\x03\x04")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "unsupported_model_file");
    let (status, body) = upload(&server, "det.tflite", &pad(b"\x1c\0\0\0NOPE")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "model_format_mismatch");
    let (status, body) = upload(&server, "det.dxmodel", b"PK").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "model_format_mismatch");
    assert!(server.files("blobs").is_empty());
    assert!(server.files("tmp").is_empty());
}

#[tokio::test]
async fn operators_read_but_do_not_upload() {
    let server = server(1024 * 1024).await;
    let (status, _) = upload_as(&server, OPERATOR, "det.onnx", &onnx_model(), &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, listed) = list(&server, OPERATOR).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["models"], json!([]));
    assert!(server.files("tmp").is_empty());
}

#[tokio::test]
async fn a_second_upload_of_the_same_file_answers_the_first() {
    let server = server(1024 * 1024).await;
    let (status, first) = upload_as(
        &server,
        ADMIN,
        "det.onnx",
        &onnx_model(),
        &[("name", "first")],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, second) = upload_as(
        &server,
        ADMIN,
        "copy.onnx",
        &onnx_model(),
        &[("name", "second")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second, first);
    let (_, listed) = list(&server, ADMIN).await;
    assert_eq!(listed["models"].as_array().unwrap().len(), 1);
    assert_eq!(server.files("blobs").len(), 1);
    assert!(server.files("tmp").is_empty());
}

#[tokio::test]
async fn onnx_inputs_outputs_and_opset_are_shown() {
    let server = server(1024 * 1024).await;
    let (_, body) = upload(&server, "det.onnx", &onnx_model()).await;
    assert_eq!(
        body["metadata"],
        json!({
            "kind": "onnx",
            "ir_version": 8,
            "opset": 17,
            "producer": "pytorch",
            "inputs": [{"name": "images", "elem_type": "float32", "shape": ["1", "3", "640", "640"]}],
            "outputs": [{"name": "boxes", "elem_type": "float32", "shape": ["batch", "84", "8400"]}],
        })
    );
}

#[tokio::test]
async fn an_unreadable_onnx_is_kept_without_metadata() {
    let server = server(1024 * 1024).await;
    let (status, body) = upload(&server, "broken.onnx", b"\x08\x08\x3a\xff\xff").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["metadata"]["kind"], "unavailable");
}

#[tokio::test]
async fn a_dxmodel_manifest_and_labels_are_shown() {
    let server = server(1024 * 1024).await;
    let (status, body) = upload(&server, "det.dxmodel", &dxmodel()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["metadata"],
        json!({
            "kind": "dxmodel",
            "manifest": {"model_id": "det", "version": "1.2.0"},
            "labels": ["person", "car"],
        })
    );
}

#[tokio::test]
async fn a_model_over_the_cap_is_refused_and_leaves_nothing() {
    let server = server(1024).await;
    let big = pad(&[b'\x08'; 1100]);
    let (status, body) = upload(&server, "big.onnx", &big).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["code"], "payload_too_large");

    let declared = request(Method::POST, "/models", ADMIN)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header(header::CONTENT_LENGTH, 64 * 1024 * 1024)
        .body(Body::empty())
        .unwrap();
    let (status, _) = send(&server.router, declared).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    let (status, _) = upload(&server, "fits.onnx", &onnx_model()).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(server.files("blobs").len(), 1);
    assert!(server.files("tmp").is_empty());
}
