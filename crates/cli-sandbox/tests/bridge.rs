//! The bridge wire, connection rules and argv plans, against the old shell's vectors.

use std::path::Path;

use cli_sandbox::bridge::{
    Allowed, BridgeRequest, Cli, ClientFrame, Connection, FixedCommand, MAX_FRAME_BYTES,
    MAX_LIVE_STREAMS, PROTOCOL_VERSION, ServerFrame, Step, WireError, decode_client_frame,
    decode_server_frame, encode_client_frame, encode_server_frame, fixed_args, parse_request, plan,
    read_frame, test_vectors,
};
use serde_json::{Value, json};

const RUN: &str = "<RUN>";

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

/// The vectors write the run dir the Windows way; elsewhere the plan joins with `/`.
fn native(text: &str) -> String {
    if cfg!(windows) {
        text.to_owned()
    } else {
        text.replace("<RUN>\\\\", "<RUN>/")
            .replace("<RUN>\\", "<RUN>/")
    }
}

fn allowed(vectors: &Value) -> Allowed {
    Allowed {
        gcs_port: u16::try_from(vectors["gcs_port"].as_u64().unwrap()).unwrap(),
    }
}

fn body_of(framed: &[u8]) -> Value {
    let length = u32::from_le_bytes(framed[..4].try_into().unwrap());
    assert_eq!(
        usize::try_from(length).unwrap(),
        framed.len() - 4,
        "the prefix is the body's length"
    );
    serde_json::from_slice(&framed[4..]).unwrap()
}

mod pipe_vectors {
    use super::*;

    #[test]
    fn client_frames() {
        let vectors = test_vectors();
        for frame in vectors["client_frames"].as_array().unwrap() {
            let parsed = decode_client_frame(frame.to_string().as_bytes())
                .unwrap_or_else(|error| panic!("{frame}: {error}"));
            if let ClientFrame::Open { request, .. } = &parsed {
                assert!(parse_request(request.clone()).is_some(), "{request}");
            }
            let encoded = encode_client_frame(&parsed).unwrap();
            assert_eq!(
                &body_of(&encoded),
                frame,
                "the server sends exactly the frame the shell reads"
            );
        }
        for frame in vectors["bad_client_frames"].as_array().unwrap() {
            assert!(
                decode_client_frame(frame.to_string().as_bytes()).is_err(),
                "{frame}"
            );
        }
        for request in vectors["unknown_requests"].as_array().unwrap() {
            assert!(parse_request(request.clone()).is_none(), "{request}");
        }
    }

    #[test]
    fn server_frames() {
        let vectors = test_vectors();
        let expected = vectors["server_frames"].as_array().unwrap();
        let frames = [
            ServerFrame::Hello {
                v: 1,
                shell: "1.0.0".into(),
                user: "pilot".into(),
            },
            ServerFrame::Started {
                s: 1,
                cli_version: Some("0.167.0".into()),
                catalog_sha: Some("ab12".into()),
            },
            ServerFrame::Started {
                s: 2,
                cli_version: None,
                catalog_sha: None,
            },
            ServerFrame::Result {
                s: 3,
                data: json!({ "started": true }),
            },
            ServerFrame::Refused {
                s: 4,
                reason: "invalid_argument:model".into(),
            },
            ServerFrame::Out {
                s: 5,
                data: "{\"type\":\"result\"}".into(),
                eol: true,
            },
            ServerFrame::Err {
                s: 5,
                data: "warn".into(),
            },
            ServerFrame::Exit {
                s: 5,
                code: Some(0),
                killed: false,
            },
            ServerFrame::Exit {
                s: 6,
                code: None,
                killed: true,
            },
        ];
        assert_eq!(frames.len(), expected.len());
        for (frame, expected) in frames.iter().zip(expected) {
            assert_eq!(&body_of(&encode_server_frame(frame).unwrap()), expected);
            assert_eq!(
                &decode_server_frame(expected.to_string().as_bytes()).unwrap(),
                frame,
                "the server reads what the shell sends"
            );
        }
        for frame in vectors["bad_server_frames"].as_array().unwrap() {
            assert!(
                decode_server_frame(frame.to_string().as_bytes()).is_err(),
                "{frame}"
            );
        }
    }

    #[test]
    fn argv_env_files() {
        let vectors = test_vectors();
        let allowed = allowed(&vectors);
        let cases = vectors["process_requests"].as_array().unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let request =
                parse_request(case["request"].clone()).unwrap_or_else(|| panic!("{name} parses"));
            let plan = plan(&request, &allowed, Path::new(RUN))
                .unwrap_or_else(|reason| panic!("{name}: {reason}"));
            let argv: Vec<String> = strings(&case["argv"])[1..]
                .iter()
                .map(|arg| native(arg))
                .collect();
            assert_eq!(plan.args(), argv, "{name}");

            let mut env = plan.env().to_vec();
            env.sort();
            let mut expected: Vec<(String, String)> = case["env"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), native(value.as_str().unwrap())))
                .collect();
            expected.sort();
            assert_eq!(env, expected, "{name}");

            let files: Vec<(String, Value)> = plan
                .files()
                .iter()
                .map(|file| {
                    let content = if file.name.ends_with(".json") {
                        serde_json::from_str(&file.content).unwrap()
                    } else {
                        Value::String(file.content.clone())
                    };
                    (file.name.to_owned(), content)
                })
                .collect();
            let expected: Vec<(String, Value)> = case["files"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            assert_eq!(files, expected, "{name}");

            match &request {
                BridgeRequest::CodexExec { model, .. }
                | BridgeRequest::CodexProbe { model, .. } => {
                    assert_eq!(plan.cli(), Cli::Codex, "{name}");
                    assert_eq!(
                        plan.pin_catalog_for(),
                        Some(model.as_str()),
                        "{name}: the catalog pin covers the model sent"
                    );
                }
                _ => {
                    assert_eq!(plan.cli(), Cli::Claude, "{name}");
                    assert_eq!(plan.pin_catalog_for(), None, "{name}");
                }
            }
        }
    }

    #[test]
    fn refusals_and_fixed_commands() {
        let vectors = test_vectors();
        let allowed = allowed(&vectors);
        let refused = vectors["refused_requests"].as_array().unwrap();
        assert!(!refused.is_empty());
        for case in refused {
            let request = parse_request(case["request"].clone())
                .unwrap_or_else(|| panic!("{} parses", case["request"]));
            assert_eq!(
                plan(&request, &allowed, Path::new(RUN)).unwrap_err(),
                case["reason"].as_str().unwrap(),
                "{}",
                case["request"]
            );
        }

        let over_cap = refused
            .iter()
            .find(|case| {
                case["request"]["mcp"]["tool_names"]
                    .as_array()
                    .is_some_and(|names| names.len() > 2)
            })
            .expect("a refusal for too many tool names");
        assert_eq!(
            over_cap["request"]["mcp"]["tool_names"]
                .as_array()
                .unwrap()
                .len(),
            129,
            "the shell refuses a turn one name over its cap"
        );
        assert_eq!(over_cap["reason"], "invalid_argument:mcp.tool_names");
        let mut at_cap = over_cap["request"].clone();
        at_cap["mcp"]["tool_names"]
            .as_array_mut()
            .unwrap()
            .truncate(128);
        let at_cap = parse_request(at_cap).expect("128 tool names parse");
        assert!(
            plan(&at_cap, &allowed, Path::new(RUN)).is_ok(),
            "the shell plans a turn with 128 tool names"
        );

        let fixed = &vectors["fixed_commands"];
        let mut checked = 0;
        let mut check = |key: &str, command: FixedCommand| {
            let expected = strings(&fixed[key]);
            assert_eq!(fixed_args(command), &expected[1..], "{key}");
            checked += 1;
        };
        check("version", FixedCommand::Version);
        check("codex_debug_models", FixedCommand::CodexDebugModels);
        for (cli, name) in [(Cli::Claude, "claude"), (Cli::Codex, "codex")] {
            check(&format!("{name}_status"), FixedCommand::Status(cli));
            check(&format!("{name}_login"), FixedCommand::Login(cli));
            check(&format!("{name}_logout"), FixedCommand::Logout(cli));
        }
        assert_eq!(
            checked,
            fixed.as_object().unwrap().len(),
            "every fixed command"
        );
    }
}

#[test]
fn a_free_text_slot_stays_in_its_argument() {
    let allowed = Allowed { gcs_port: 8000 };
    let schema = "{\"type\": \"object\",  \"additionalProperties\": false, \"properties\": \
                  {\"reply\": {\"type\": [\"string\", \"null\"]}}}";
    let request = BridgeRequest::ClaudeStream {
        model: "claude-sonnet-5-5".into(),
        system: "--dangerously-skip-permissions".into(),
        schema: schema.into(),
        mcp: None,
    };
    let planned = plan(&request, &allowed, Path::new(RUN)).unwrap();
    assert!(
        !planned
            .args()
            .iter()
            .any(|arg| arg.contains("--dangerously-skip-permissions")),
        "{:?}",
        planned.args()
    );
    let system: Vec<&str> = planned
        .files()
        .iter()
        .filter(|file| file.name == "system.md")
        .map(|file| file.content.as_str())
        .collect();
    assert_eq!(system, ["--dangerously-skip-permissions"]);
    let schema_args: Vec<&String> = planned
        .args()
        .iter()
        .filter(|arg| arg.contains("additionalProperties"))
        .collect();
    assert_eq!(
        schema_args,
        [&format!("--json-schema={schema}")],
        "the schema, spaces and all, is one argument"
    );

    let dashed = BridgeRequest::ClaudeStream {
        model: "-x".into(),
        system: "s".into(),
        schema: "{}".into(),
        mcp: None,
    };
    assert_eq!(
        plan(&dashed, &allowed, Path::new(RUN)).unwrap_err(),
        "invalid_argument:model"
    );
}

fn greeted() -> Connection {
    let mut connection = Connection::new("1.0.0", "pilot");
    assert_eq!(
        connection.step(
            ClientFrame::Hello {
                v: PROTOCOL_VERSION
            },
            0
        ),
        Step::Reply(ServerFrame::Hello {
            v: PROTOCOL_VERSION,
            shell: "1.0.0".into(),
            user: "pilot".into(),
        })
    );
    connection
}

fn open(s: u32) -> ClientFrame {
    ClientFrame::Open {
        s,
        request: json!({ "op": "status", "cli": "claude" }),
    }
}

fn status(s: u32) -> Step {
    Step::Start {
        s,
        request: BridgeRequest::Status { cli: Cli::Claude },
    }
}

#[test]
fn connection_rules() {
    assert_eq!(
        Connection::new("1.0.0", "pilot").step(open(1), 0),
        Step::Close,
        "a frame before hello"
    );
    assert_eq!(
        Connection::new("1.0.0", "pilot").step(
            ClientFrame::Hello {
                v: PROTOCOL_VERSION + 1
            },
            0
        ),
        Step::Close,
        "another protocol version"
    );
    assert_eq!(
        greeted().step(
            ClientFrame::Hello {
                v: PROTOCOL_VERSION
            },
            0
        ),
        Step::Close,
        "a second hello"
    );

    let mut connection = greeted();
    assert_eq!(connection.step(open(3), 0), status(3));
    assert_eq!(
        connection.step(open(3), 1),
        Step::Close,
        "a reused stream id"
    );
    let mut connection = greeted();
    assert_eq!(connection.step(open(5), 0), status(5));
    assert_eq!(
        connection.step(open(4), 1),
        Step::Close,
        "a smaller stream id"
    );

    let mut connection = greeted();
    let unknown = ClientFrame::Open {
        s: 1,
        request: json!({ "op": "run", "argv": ["calc.exe"] }),
    };
    assert_eq!(
        connection.step(unknown, 0),
        Step::Reply(ServerFrame::Refused {
            s: 1,
            reason: "unknown_request".into(),
        })
    );
    assert_eq!(
        connection.step(open(2), 0),
        status(2),
        "the refusal ends only that stream"
    );
    assert_eq!(
        connection.step(open(3), MAX_LIVE_STREAMS),
        Step::Reply(ServerFrame::Refused {
            s: 3,
            reason: "busy".into(),
        }),
        "a ninth live stream"
    );
    assert_eq!(connection.step(open(4), MAX_LIVE_STREAMS - 1), status(4));
    assert_eq!(
        connection.step(
            ClientFrame::Stdin {
                s: 4,
                data: "x".into()
            },
            1
        ),
        Step::Stdin {
            s: 4,
            data: "x".into()
        }
    );
    assert_eq!(
        connection.step(ClientFrame::StdinClose { s: 4 }, 1),
        Step::CloseStdin { s: 4 }
    );
    assert_eq!(
        connection.step(ClientFrame::Kill { s: 4 }, 1),
        Step::Kill { s: 4 }
    );
}

fn framed(length: u32, body: &[u8]) -> Vec<u8> {
    let mut bytes = length.to_le_bytes().to_vec();
    bytes.extend_from_slice(body);
    bytes
}

#[tokio::test]
async fn oversized_or_cut_frames() {
    let over = u32::try_from(MAX_FRAME_BYTES + 1).unwrap();
    let bytes = framed(over, b"");
    let mut reader = &bytes[..];
    assert!(
        matches!(read_frame(&mut reader).await, Err(WireError::TooLarge(length)) if length == MAX_FRAME_BYTES + 1),
        "a prefix over the cap is refused before its body is read"
    );
    let bytes = framed(u32::MAX, b"");
    let mut reader = &bytes[..];
    assert!(matches!(
        read_frame(&mut reader).await,
        Err(WireError::TooLarge(_))
    ));

    let bytes = framed(10, b"{");
    let mut reader = &bytes[..];
    assert!(
        matches!(read_frame(&mut reader).await, Err(WireError::Io(_))),
        "a body cut short"
    );
    let bytes = framed(u32::try_from(MAX_FRAME_BYTES).unwrap(), b"{}");
    let mut reader = &bytes[..];
    assert!(
        matches!(read_frame(&mut reader).await, Err(WireError::Io(_))),
        "a frame of exactly the cap is read, and cut"
    );

    let body = br#"{"t":"kill","s":9}"#;
    let bytes = framed(u32::try_from(body.len()).unwrap(), body);
    let mut reader = &bytes[..];
    assert_eq!(read_frame(&mut reader).await.unwrap(), Some(body.to_vec()));
    assert_eq!(
        read_frame(&mut reader).await.unwrap(),
        None,
        "a clean end at a frame boundary"
    );
    let mut empty: &[u8] = &[];
    assert_eq!(read_frame(&mut empty).await.unwrap(), None);
}
