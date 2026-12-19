//! The tool registry and how a tool is called.
//!
//! The registry is built from the mounted routes: a `Read` route is a tool the assistant calls
//! directly, a `ReadWithin` route one it calls with only the listed parameter values, a
//! `Proposal` route a card tool whose call only drafts an approval card (G7-03), and a
//! `Forbidden` route is not in the registry at all. Neither is a route only a service token may
//! call. A caller is offered only the tools their role reaches.
//!
//! A call is a GET through the server's own router, carrying the operator's session cookie. It
//! meets the same Host check, gate, auth, and handler as the screen's request, so a tool can
//! never do or see more than its operator can. An approved card's requests go the same way, as
//! the approver.

use std::collections::BTreeMap;
use std::sync::Mutex;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, header};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value, json};
use simi_http::{AssistantClass, Auth, Role, RouteInfo, SESSION_COOKIE};
use simi_secrets::Secret;
use tower::ServiceExt;
use utoipa::openapi::OpenApi;

use crate::cards::{CARD_RULE, Draft, MAX_BASIS_PER_CARD, is_confirmation};
use crate::evidence::EvidenceRow;
use crate::provider::{CITE_RULE, VEHICLE_RULE};
use crate::survey::TurnSurvey;

/// Tool calls one turn may make.
pub const MAX_CALLS_PER_TURN: usize = 8;
const MAX_RESULT_BYTES: usize = 256 * 1024;
/// The arguments a card tool takes besides its route's parameters.
const CARD_ARGUMENTS: [&str; 3] = ["body", "basis", "card"];
/// A name `AllowedHosts` always answers, so a tool request passes the Host check as a local one.
const LOCAL_HOST: &str = "localhost";
/// Everything but letters, digits, `-`, `_`, and `~` is escaped, so an argument cannot add a
/// path segment, a `..`, or a query field.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'~');

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    /// Called directly.
    Read,
    /// A call drafts an approval card. Never sent by a tool call.
    Proposal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Path,
    Query,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Param {
    name: String,
    place: Place,
    required: bool,
    /// The only values a call may give, for a `ReadWithin` route's parameter.
    allowed: Option<&'static [&'static str]>,
}

/// One route offered to the assistant.
#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    /// `<domain>_<operation>`, such as `ops_list_vehicles`.
    pub name: String,
    pub kind: ToolKind,
    /// The role a session needs to call it; `None` when any caller may.
    pub role: Option<Role>,
    pub method: Method,
    /// The full path, in OpenAPI syntax.
    pub path: String,
    pub description: String,
    /// The JSON Schema of the arguments: the route's path and query parameters, and for a card
    /// tool its `body`, `basis` and `card`.
    pub input_schema: Value,
    params: Vec<Param>,
    /// The operation's own summary, or its method and path, for a card's request.
    summary: String,
    /// Whether the route takes a JSON body, and whether it must have one.
    body: Option<BodyNeed>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyNeed {
    Optional,
    Required,
}

/// Every tool, by name.
#[derive(Debug, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Tool>,
}

impl ToolRegistry {
    /// `openapi` is the document of the same routes; descriptions and parameters come from it.
    ///
    /// # Panics
    ///
    /// When two tools get the same name, a name is not 1 to 64 letters, digits, `_`, or `-`, a
    /// `ReadWithin` route has no parameter by its name, or a `Proposal` route has a parameter
    /// named `body`, `basis`, or `card`. All are mistakes in code that any test assembling the
    /// routes finds.
    pub fn new(routes: impl IntoIterator<Item = RouteInfo>, openapi: &OpenApi) -> ToolRegistry {
        let document = serde_json::to_value(openapi).expect("an OpenAPI document serializes");
        let mut tools = BTreeMap::new();
        for route in routes {
            let (kind, within) = match (route.assistant, route.auth) {
                (AssistantClass::Forbidden, _) | (_, Auth::ServiceToken(_)) => continue,
                (AssistantClass::Read, _) => (ToolKind::Read, None),
                (AssistantClass::ReadWithin { param, values }, _) => {
                    (ToolKind::Read, Some((param, values)))
                }
                (AssistantClass::Proposal, _) => (ToolKind::Proposal, None),
            };
            let operation = &document["paths"][&route.path][route.method.as_str().to_lowercase()];
            let mut tool = tool(&route, kind, operation, &document["components"]["schemas"]);
            if let Some((param, values)) = within {
                tool.restrict(param, values);
            }
            if let Some(other) = tools.insert(tool.name.clone(), tool) {
                panic!(
                    "two assistant tools are named {:?}; rename the handler of {} {}",
                    other.name, other.method, other.path
                );
            }
        }
        ToolRegistry { tools }
    }

    pub fn get(&self, name: &str) -> Option<&Tool> {
        self.tools.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Tool> {
        self.tools.values()
    }
}

impl Tool {
    /// Whether a session of `role` may call it.
    pub fn reached_by(&self, role: Role) -> bool {
        self.role.is_none_or(|needed| role >= needed)
    }

    /// The route's path and query parameters of a call, without a card tool's own arguments.
    pub(crate) fn route_arguments(&self, arguments: &Map<String, Value>) -> Map<String, Value> {
        let mut route = arguments.clone();
        if self.kind == ToolKind::Proposal {
            for name in CARD_ARGUMENTS {
                route.remove(name);
            }
        }
        route
    }

    /// The path, with `arguments` filled in, of a call.
    pub(crate) fn uri(&self, arguments: &Map<String, Value>) -> Result<String, CallError> {
        uri(self, arguments)
    }

    /// The body a card tool's call gives, checked against whether the route takes one.
    pub(crate) fn card_body(
        &self,
        arguments: &Map<String, Value>,
    ) -> Result<Option<Map<String, Value>>, CallError> {
        match (self.body, arguments.get("body")) {
            (Some(_), Some(Value::Object(body))) => Ok(Some(body.clone())),
            (Some(BodyNeed::Optional) | None, None) => Ok(None),
            _ => Err(CallError::InvalidArguments),
        }
    }

    pub(crate) fn summary(&self) -> &str {
        &self.summary
    }

    fn restrict(&mut self, name: &str, values: &'static [&'static str]) {
        let param = self
            .params
            .iter_mut()
            .find(|param| param.name == name)
            .unwrap_or_else(|| panic!("{} {} has no parameter {name:?}", self.method, self.path));
        param.allowed = Some(values);
        self.input_schema["properties"][name] = json!({ "type": "string", "enum": values });
    }
}

fn tool(route: &RouteInfo, kind: ToolKind, operation: &Value, schemas: &Value) -> Tool {
    let operation_id = operation["operationId"]
        .as_str()
        .unwrap_or_else(|| panic!("{} {} has no operationId", route.method, route.path));
    let domain = route
        .path
        .strip_prefix("/api/")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("gcs");
    let name = format!("{domain}_{operation_id}");
    assert!(
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "{name:?} is not a tool name"
    );
    let mut params = Vec::new();
    let mut properties = Map::new();
    let mut required = Vec::new();
    for param in operation["parameters"].as_array().into_iter().flatten() {
        let place = match param["in"].as_str() {
            Some("path") => Place::Path,
            Some("query") => Place::Query,
            _ => continue,
        };
        let Some(name) = param["name"].as_str() else {
            continue;
        };
        let needed = place == Place::Path || param["required"] == true;
        let mut schema = resolved(&param["schema"], schemas, &mut Vec::new());
        if let (Value::Object(schema), Some(text)) = (&mut schema, param["description"].as_str()) {
            schema.insert("description".to_owned(), text.into());
        }
        properties.insert(name.to_owned(), schema);
        if needed {
            required.push(Value::from(name));
        }
        params.push(Param {
            name: name.to_owned(),
            place,
            required: needed,
            allowed: None,
        });
    }
    let summary = [&operation["summary"], &operation["description"]]
        .into_iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    let mut description = if summary.is_empty() {
        format!(
            "{} {}\n{VEHICLE_RULE}\n{CITE_RULE}",
            route.method, route.path
        )
    } else {
        format!(
            "{summary}\n{} {}\n{VEHICLE_RULE}\n{CITE_RULE}",
            route.method, route.path
        )
    };
    let summary = if summary.is_empty() {
        format!("{} {}", route.method, route.path)
    } else {
        summary
    };
    let mut body = None;
    if kind == ToolKind::Proposal {
        description = format!("{CARD_RULE}\n{description}");
        if let Some(clash) = CARD_ARGUMENTS
            .iter()
            .find(|name| properties.contains_key(**name))
        {
            panic!(
                "{} {} has a parameter named {clash:?}, which a card tool takes itself",
                route.method, route.path
            );
        }
        properties.retain(|name, _| !is_confirmation(name));
        required.retain(|name| name.as_str().is_some_and(|name| !is_confirmation(name)));
        let request_body = &operation["requestBody"];
        let body_schema = &request_body["content"]["application/json"]["schema"];
        if !body_schema.is_null() {
            let mut schema = resolved(body_schema, schemas, &mut Vec::new());
            without_confirmations(&mut schema);
            properties.insert("body".to_owned(), schema);
            body = Some(if request_body["required"] == true {
                required.push("body".into());
                BodyNeed::Required
            } else {
                BodyNeed::Optional
            });
        }
        properties.insert("basis".to_owned(), basis_schema());
        required.push("basis".into());
        properties.insert(
            "card".to_owned(),
            json!({
                "type": "string",
                "description": "The id of a card this turn drafted, to add this request to it. \
                    Absent: a new card.",
            }),
        );
    }
    let role = match route.auth {
        Auth::Session(role) => Some(role),
        Auth::Public | Auth::OwnAccount | Auth::ServiceToken(_) => None,
    };
    Tool {
        name,
        kind,
        role,
        method: route.method.clone(),
        path: route.path.clone(),
        description,
        input_schema: json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        }),
        params,
        summary,
        body,
    }
}

fn basis_schema() -> Value {
    json!({
        "type": "array",
        "minItems": 1,
        "maxItems": MAX_BASIS_PER_CARD,
        "description": "The values this turn's reads returned that the change relies on, each by \
            its row's source_id and its JSON Pointer.",
        "items": {
            "type": "object",
            "properties": {
                "source_id": { "type": "string" },
                "path": { "type": "string" },
            },
            "required": ["source_id", "path"],
            "additionalProperties": false,
        },
    })
}

/// A schema with every `$ref` to a component replaced by the component, at any depth. A
/// component that refers back to one it is inside becomes `{}`.
fn resolved(schema: &Value, schemas: &Value, inside: &mut Vec<String>) -> Value {
    match schema {
        Value::Null => json!({}),
        Value::Object(fields) => {
            if let Some(name) = fields
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|reference| reference.strip_prefix("#/components/schemas/"))
            {
                if inside.iter().any(|seen| seen == name) || schemas.get(name).is_none() {
                    return json!({});
                }
                inside.push(name.to_owned());
                let component = resolved(&schemas[name], schemas, inside);
                inside.pop();
                return component;
            }
            Value::Object(
                fields
                    .iter()
                    .map(|(key, value)| (key.clone(), resolved_part(value, schemas, inside)))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// [`resolved`] for a value inside a schema, where `null` stays `null`.
fn resolved_part(value: &Value, schemas: &Value, inside: &mut Vec<String>) -> Value {
    match value {
        Value::Object(_) => resolved(value, schemas, inside),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| resolved_part(item, schemas, inside))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Removes every property named `confirm` or `confirm_*`, at any depth, and its `required` entry.
fn without_confirmations(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            if let Some(Value::Object(properties)) = fields.get_mut("properties") {
                properties.retain(|name, _| !is_confirmation(name));
            }
            if let Some(Value::Array(required)) = fields.get_mut("required") {
                required.retain(|name| name.as_str().is_none_or(|name| !is_confirmation(name)));
            }
            fields.values_mut().for_each(without_confirmations);
        }
        Value::Array(items) => items.iter_mut().for_each(without_confirmations),
        _ => {}
    }
}

/// Why a tool call gave no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallError {
    UnknownTool,
    TooManyCalls,
    /// An argument the tool does not take, a missing one, or one that is not a string, number,
    /// or boolean.
    InvalidArguments,
    /// The route answered with an error, such as `unauthorized` once the session ended.
    Refused {
        status: u16,
        code: String,
    },
    ResultTooLarge,
    NotJson,
    /// A card call past [`crate::cards::MAX_CARDS_PER_TURN`] new cards this turn.
    CardLimit,
    /// A card call adding to a card that holds [`crate::cards::MAX_REQUESTS_PER_CARD`] requests.
    CardRequestLimit,
    /// A card call naming a card this turn did not draft.
    UnknownCard,
    /// A card call whose basis is missing, empty, too long, or cites anything but a value this
    /// turn's reads returned.
    InvalidBasis,
    /// A card call setting a `confirm` or `confirm_*` field: a card never stands in for a
    /// human's confirmation.
    ConfirmationRefused,
    /// A survey change to a field the model may not set.
    SurveyFieldNotSettable,
    /// A survey number the operator did not write this turn, or a cleared battery limit.
    SurveyValueNotSaid,
    /// A survey change after this turn's plan call took its snapshot.
    SurveyDraftFrozen,
    /// Another run holds the planner. Its id is never passed on.
    SurveyRunBusy,
    /// The turn ended while the call ran.
    TurnEnded,
}

impl CallError {
    pub(crate) fn code(&self) -> &str {
        match self {
            CallError::UnknownTool => "unknown_tool",
            CallError::TooManyCalls => "tool_call_limit",
            CallError::InvalidArguments => "invalid_arguments",
            CallError::Refused { code, .. } => code,
            CallError::ResultTooLarge => "result_too_large",
            CallError::NotJson => "not_json",
            CallError::CardLimit => "card_limit",
            CallError::CardRequestLimit => "card_request_limit",
            CallError::UnknownCard => "unknown_card",
            CallError::InvalidBasis => "invalid_basis",
            CallError::ConfirmationRefused => "card_confirmation_refused",
            CallError::SurveyFieldNotSettable => "survey_field_not_settable",
            CallError::SurveyValueNotSaid => "survey_value_not_said",
            CallError::SurveyDraftFrozen => "survey_draft_frozen",
            CallError::SurveyRunBusy => "survey_run_busy",
            CallError::TurnEnded => "assistant_turn_ended",
        }
    }
}

/// The registry and the router its tools are called through.
pub(crate) struct Toolbox {
    pub(crate) registry: ToolRegistry,
    router: Router,
}

impl Toolbox {
    pub(crate) fn new(registry: ToolRegistry, router: Router) -> Toolbox {
        Toolbox { registry, router }
    }

    /// Calls a `Read` tool as the operator whose session cookie is `session`.
    pub(crate) async fn read(
        &self,
        tool: &Tool,
        arguments: &Map<String, Value>,
        session: &Secret,
    ) -> Result<Value, CallError> {
        if tool.kind != ToolKind::Read {
            return Err(CallError::UnknownTool);
        }
        let uri = uri(tool, arguments)?;
        let request = request(&Method::GET, &uri, session)
            .body(Body::empty())
            .map_err(|_| CallError::InvalidArguments)?;
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .unwrap_or_else(|never| match never {});
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_RESULT_BYTES)
            .await
            .map_err(|_| CallError::ResultTooLarge)?;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).map_err(|_| CallError::NotJson)?
        };
        if status.is_success() {
            Ok(body)
        } else {
            Err(CallError::Refused {
                status: status.as_u16(),
                code: body["code"].as_str().unwrap_or("error").to_owned(),
            })
        }
    }

    /// Sends one request of an approved card as the approver whose session cookie is `session`.
    /// Called only by [`crate::cards`] once the card is claimed. The answer's body is `None`
    /// when it is empty, not JSON, or past the read cap.
    pub(crate) async fn send(
        &self,
        method: &Method,
        uri: &str,
        body: Option<&Map<String, Value>>,
        session: &Secret,
    ) -> Sent {
        self.exchange(method, uri, body, session, MAX_RESULT_BYTES)
            .await
    }

    /// One request to a constant path as the operator whose session cookie is `session`,
    /// reading at most `cap` bytes of the answer: the consent read, and the survey planner's
    /// start, read and cancel. The answer's body is `None` when it is empty, not JSON, or past
    /// `cap`.
    pub(crate) async fn exchange(
        &self,
        method: &Method,
        uri: &str,
        body: Option<&Map<String, Value>>,
        session: &Secret,
        cap: usize,
    ) -> Sent {
        let built = match body {
            Some(body) => request(method, uri, session)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(Value::Object(body.clone()).to_string())),
            None => request(method, uri, session).body(Body::empty()),
        };
        let Ok(built) = built else {
            return Sent {
                status: None,
                body: None,
            };
        };
        let response = self
            .router
            .clone()
            .oneshot(built)
            .await
            .unwrap_or_else(|never| match never {});
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), cap)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        Sent {
            status: Some(status),
            body,
        }
    }
}

/// What the router answered a card's request. `status` is `None` only for a request that could
/// not be built, which is never sent.
pub(crate) struct Sent {
    pub(crate) status: Option<u16>,
    pub(crate) body: Option<Value>,
}

/// A request through the router as the local operator holding `session`.
fn request(method: &Method, uri: &str, session: &Secret) -> axum::http::request::Builder {
    Request::builder()
        .method(method.clone())
        .uri(uri)
        .header(header::HOST, LOCAL_HOST)
        .header(
            header::COOKIE,
            format!("{SESSION_COOKIE}={}", session.expose()),
        )
}

fn uri(tool: &Tool, arguments: &Map<String, Value>) -> Result<String, CallError> {
    if arguments
        .keys()
        .any(|key| !tool.params.iter().any(|param| &param.name == key))
    {
        return Err(CallError::InvalidArguments);
    }
    let mut path = tool.path.clone();
    let mut query = Vec::new();
    for param in &tool.params {
        let value = match arguments.get(&param.name) {
            Some(Value::String(text)) if !text.is_empty() => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::Bool(flag)) => flag.to_string(),
            None if !param.required => continue,
            _ => return Err(CallError::InvalidArguments),
        };
        if param
            .allowed
            .is_some_and(|allowed| !allowed.contains(&value.as_str()))
        {
            return Err(CallError::InvalidArguments);
        }
        let escaped = utf8_percent_encode(&value, ESCAPED).to_string();
        match param.place {
            Place::Path => path = path.replace(&format!("{{{}}}", param.name), &escaped),
            Place::Query => query.push(format!(
                "{}={escaped}",
                utf8_percent_encode(&param.name, ESCAPED)
            )),
        }
    }
    if query.is_empty() {
        Ok(path)
    } else {
        Ok(format!("{path}?{}", query.join("&")))
    }
}

/// What a tool returned, as evidence rows, with the call it came from.
///
/// Rows are named `<tool>#<call>`. A list, at the top or in a field, gives one row per item,
/// `<tool>#<call>/<i>` or `<tool>#<call>/<field>/<i>`; the other fields of an object stay in
/// its own row. Each list's length may be cited as a list-length card.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ToolRows {
    pub(crate) tool: String,
    pub(crate) call: usize,
    /// The arguments the model gave the call. A leaf equal to one of them is not a fact.
    pub(crate) arguments: Map<String, Value>,
    /// The turn clock when the route answered, Unix milliseconds.
    pub(crate) read_at_ms: i64,
    pub(crate) rows: Vec<EvidenceRow>,
    pub(crate) counts: Vec<ListCount>,
}

/// The length of a list a call returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListCount {
    pub(crate) len: usize,
    /// The last word of the list's field name, or of the tool's for a list the tool returned
    /// whole: `vehicles` for `fleet_list_vehicles`.
    pub(crate) name: String,
    /// The list's field, `None` for a list the tool returned whole.
    pub(crate) field: Option<String>,
}

impl ToolRows {
    pub(crate) fn of(
        tool: &str,
        call: usize,
        arguments: Map<String, Value>,
        read_at_ms: i64,
        body: Value,
    ) -> ToolRows {
        let base = format!("{tool}#{call}");
        let mut rows = Vec::new();
        let mut counts = Vec::new();
        match body {
            Value::Array(items) => {
                counts.push(ListCount {
                    len: items.len(),
                    name: last_word(tool).to_owned(),
                    field: None,
                });
                rows.extend(items_as_rows(&base, items));
            }
            Value::Object(fields) => {
                let mut own = Map::new();
                for (field, value) in fields {
                    match value {
                        Value::Array(items) if items.iter().all(Value::is_object) => {
                            counts.push(ListCount {
                                len: items.len(),
                                name: last_word(&field).to_owned(),
                                field: Some(field.clone()),
                            });
                            rows.extend(items_as_rows(&format!("{base}/{field}"), items));
                        }
                        value => {
                            own.insert(field, value);
                        }
                    }
                }
                if !own.is_empty() {
                    rows.insert(
                        0,
                        EvidenceRow {
                            source_id: base,
                            fields: own,
                        },
                    );
                }
            }
            Value::Null => {}
            scalar => rows.push(EvidenceRow {
                source_id: base,
                fields: Map::from_iter([("value".to_owned(), scalar)]),
            }),
        }
        ToolRows {
            tool: tool.to_owned(),
            call,
            arguments,
            read_at_ms,
            rows,
            counts,
        }
    }
}

/// The noun a list's name ends with: `vehicles` for `fleet_list_vehicles`.
fn last_word(name: &str) -> &str {
    name.rsplit('_').next().unwrap_or(name)
}

fn items_as_rows(base: &str, items: Vec<Value>) -> impl Iterator<Item = EvidenceRow> + '_ {
    items.into_iter().enumerate().map(move |(i, item)| {
        let fields = match item {
            Value::Object(fields) => fields,
            value => Map::from_iter([("value".to_owned(), value)]),
        };
        EvidenceRow {
            source_id: format!("{base}/{i}"),
            fields,
        }
    })
}

/// One turn's permission to call tools: whose session the calls carry, the role it had when
/// the turn began, and what the calls returned. It exists from the turn's start to its end, so
/// a call after the turn finds no grant.
pub(crate) struct Grant {
    session: Secret,
    pub(crate) role: Role,
    calls: Mutex<GrantCalls>,
    /// The survey draft of a turn that carries one.
    pub(crate) survey: Option<TurnSurvey>,
}

#[derive(Default)]
struct GrantCalls {
    started: usize,
    results: Vec<ToolRows>,
    /// The cards this turn's card calls drafted, in order. Stored only if the turn succeeds.
    drafts: Vec<Draft>,
    /// A call was refused as `unauthorized`: the session ended, by logout, expiry, or a role
    /// change. No further call is sent.
    session_ended: bool,
}

impl Grant {
    pub(crate) fn new(session: Secret, role: Role, survey: Option<TurnSurvey>) -> Grant {
        Grant {
            session,
            role,
            calls: Mutex::new(GrantCalls::default()),
            survey,
        }
    }

    pub(crate) fn session(&self) -> &Secret {
        &self.session
    }

    /// The number of the next call, from 1. Past the turn's limit or after the session ended,
    /// why there is none.
    pub(crate) fn start_call(&self) -> Result<usize, CallError> {
        let mut calls = self.calls.lock().expect("grant lock");
        if calls.session_ended {
            return Err(CallError::Refused {
                status: 401,
                code: "unauthorized".to_owned(),
            });
        }
        if calls.started >= MAX_CALLS_PER_TURN {
            return Err(CallError::TooManyCalls);
        }
        calls.started += 1;
        Ok(calls.started)
    }

    pub(crate) fn end_session(&self) {
        self.calls.lock().expect("grant lock").session_ended = true;
    }

    pub(crate) fn session_ended(&self) -> bool {
        self.calls.lock().expect("grant lock").session_ended
    }

    pub(crate) fn keep(&self, rows: ToolRows) {
        self.calls.lock().expect("grant lock").results.push(rows);
    }

    pub(crate) fn results(&self) -> Vec<ToolRows> {
        self.calls.lock().expect("grant lock").results.clone()
    }

    /// Runs `f` on this turn's drafts, under the grant's lock.
    pub(crate) fn with_drafts<T>(&self, f: impl FnOnce(&mut Vec<Draft>) -> T) -> T {
        f(&mut self.calls.lock().expect("grant lock").drafts)
    }

    pub(crate) fn take_drafts(&self) -> Vec<Draft> {
        std::mem::take(&mut self.calls.lock().expect("grant lock").drafts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_become_one_row_per_item_and_a_count() {
        let rows = ToolRows::of(
            "ops_list_vehicles",
            2,
            Map::new(),
            7,
            json!({ "vehicles": [{ "sysid": 3 }, { "sysid": 4 }], "mono_ms": 7, "tags": ["a"] }),
        );
        let ids: Vec<&str> = rows.rows.iter().map(|r| r.source_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "ops_list_vehicles#2",
                "ops_list_vehicles#2/vehicles/0",
                "ops_list_vehicles#2/vehicles/1",
            ]
        );
        assert_eq!(rows.rows[0].fields["tags"], json!(["a"]));
        assert_eq!(
            rows.counts,
            [ListCount {
                len: 2,
                name: "vehicles".to_owned(),
                field: Some("vehicles".to_owned()),
            }]
        );
        assert_eq!(
            (rows.tool.as_str(), rows.call, rows.read_at_ms),
            ("ops_list_vehicles", 2, 7),
            "the rows keep the call they came from"
        );
        assert_eq!(
            ToolRows::of("fleet_list_vehicles", 1, Map::new(), 7, json!([1, 2, 3])).counts,
            [ListCount {
                len: 3,
                name: "vehicles".to_owned(),
                field: None,
            }],
            "a whole list is named by the tool name's last word, not fleet or list"
        );
        assert_eq!(
            ToolRows::of("t", 1, Map::new(), 7, json!(5)).rows[0].fields["value"],
            5
        );
    }

    fn sample() -> Tool {
        Tool {
            name: "ops_get_vehicle".to_owned(),
            kind: ToolKind::Read,
            role: Some(Role::Operator),
            method: Method::GET,
            path: "/api/ops/v1/vehicles/{sysid}".to_owned(),
            description: String::new(),
            input_schema: json!({}),
            params: vec![
                Param {
                    name: "sysid".to_owned(),
                    place: Place::Path,
                    required: true,
                    allowed: None,
                },
                Param {
                    name: "since".to_owned(),
                    place: Place::Query,
                    required: false,
                    allowed: None,
                },
            ],
            summary: String::new(),
            body: None,
        }
    }

    fn args(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(fields) => fields,
            other => panic!("{other} is not an object"),
        }
    }

    #[test]
    fn arguments_cannot_leave_their_place_in_the_uri() {
        let tool = sample();
        assert_eq!(
            uri(&tool, &args(json!({ "sysid": 3 }))).unwrap(),
            "/api/ops/v1/vehicles/3"
        );
        assert_eq!(
            uri(
                &tool,
                &args(json!({ "sysid": "../../x?y=1", "since": "a&b=c" }))
            )
            .unwrap(),
            "/api/ops/v1/vehicles/%2E%2E%2F%2E%2E%2Fx%3Fy%3D1?since=a%26b%3Dc"
        );
        for bad in [
            json!({}),
            json!({ "sysid": "" }),
            json!({ "sysid": [3] }),
            json!({ "sysid": 3, "role": "admin" }),
        ] {
            assert_eq!(
                uri(&tool, &args(bad.clone())),
                Err(CallError::InvalidArguments),
                "{bad}"
            );
        }
    }

    #[test]
    fn body_schemas_resolve_every_ref_and_offer_no_confirmation() {
        let schemas = json!({
            "Answers": {
                "type": "object",
                "properties": {
                    "frame": { "$ref": "#/components/schemas/Frame" },
                    "items": { "type": "array", "items": { "$ref": "#/components/schemas/Frame" } },
                    "confirm_reset": { "type": "boolean" },
                },
                "required": ["frame", "confirm_reset"],
            },
            "Frame": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "parent": { "$ref": "#/components/schemas/Frame" },
                    "confirm": { "type": "boolean", "nullable": null },
                },
            },
        });
        let mut body = resolved(
            &json!({ "$ref": "#/components/schemas/Answers" }),
            &schemas,
            &mut Vec::new(),
        );
        without_confirmations(&mut body);
        assert!(!body.to_string().contains("$ref"), "{body}");
        assert_eq!(
            body["properties"]["frame"]["properties"]["name"]["type"],
            "string"
        );
        assert_eq!(
            body["properties"]["items"]["items"]["properties"]["name"]["type"],
            "string"
        );
        assert_eq!(
            body["properties"]["frame"]["properties"]["parent"],
            json!({}),
            "a component inside itself stops"
        );
        assert_eq!(body["required"], json!(["frame"]));
        assert!(!body.to_string().contains("confirm"), "{body}");
    }

    #[test]
    fn a_restricted_parameter_takes_only_its_listed_values() {
        let mut tool = sample();
        tool.restrict("since", &["today", "week"]);
        assert_eq!(
            tool.input_schema["properties"]["since"],
            json!({ "type": "string", "enum": ["today", "week"] })
        );
        assert_eq!(
            uri(&tool, &args(json!({ "sysid": 3, "since": "week" }))).unwrap(),
            "/api/ops/v1/vehicles/3?since=week"
        );
        assert_eq!(
            uri(&tool, &args(json!({ "sysid": 3, "since": "year" }))),
            Err(CallError::InvalidArguments)
        );
    }
}
