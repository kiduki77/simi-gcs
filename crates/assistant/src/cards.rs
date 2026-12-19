//! Approval cards (G7-03, spec PLT-34, appendix B `AssistantCardExecute`).
//!
//! A card tool call during a turn only drafts a card: its requests and its basis, the values
//! this turn's reads returned that the change relies on. The drafts are stored when the turn
//! succeeds. The owner's approve re-reads the basis as the approver and refuses the card as
//! stale when a cited value, or the list item holding it, changed or cannot be read. Otherwise
//! it claims the card once and sends each request through the served router as the approver, in
//! order, stopping at the first failure. Each request meets its own route's Host check, gate,
//! role, audit, and armed guard, exactly as the screen's request does.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::Duration;

use axum::http::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use simi_http::Role;
use simi_secrets::Secret;
use simi_store::rusqlite::{self, OptionalExtension, params};
use simi_store::{Durability, StoreError};
use utoipa::ToSchema;

use crate::error::AssistantError;
use crate::facts::{array_index, canonical_pointer, parse_pointer};
use crate::tools::{CallError, Grant, Tool, ToolKind, ToolRows};
use crate::{Assistant, now_ms};

/// How long a drafted card may be approved.
pub const CARD_TTL: Duration = Duration::from_secs(15 * 60);
/// New cards one turn may draft.
pub const MAX_CARDS_PER_TURN: usize = 5;
pub const MAX_REQUESTS_PER_CARD: usize = 5;
pub const MAX_BASIS_PER_CARD: usize = 16;
/// The most of a step's answer body a card keeps.
const MAX_STEP_BODY_BYTES: usize = 64 * 1024;
/// Cards that ended are kept this long.
const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The first line of every card tool's description.
pub(crate) const CARD_RULE: &str = concat!(
    "A card tool: calling it sends nothing. It drafts an approval card the operator approves ",
    "or ignores, and the reply shows it. Give `basis`, the source_id and JSON Pointer of each ",
    "value this turn's reads returned that the change relies on. Cite stable values, such as a ",
    "setting, a parameter row, or one vehicle's field from ops_get_vehicle, and never an item of ",
    "a list with live fields: a card whose cited value or list item changed before approval is ",
    "refused as stale. Give `card`, an id this turn drafted, to add the request to that card. ",
    "Never set a confirm field: a card never confirms for the operator."
);

/// A field name that stands for a human's confirmation, which a card never carries.
pub(crate) fn is_confirmation(name: &str) -> bool {
    name == "confirm" || name.starts_with("confirm_")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CardState {
    /// Drafted, waiting for its owner.
    Pending,
    /// Approved; its requests are being sent.
    Running,
    /// Every request was applied.
    Done,
    /// A request failed; the ones after it were not sent.
    Failed,
    /// Its basis changed or could not be read at approval. Nothing was sent.
    Stale,
    /// Approved too late. Nothing was sent.
    Expired,
    /// The process ended while it ran. It is never sent again.
    Interrupted,
}

impl CardState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            CardState::Pending => "pending",
            CardState::Running => "running",
            CardState::Done => "done",
            CardState::Failed => "failed",
            CardState::Stale => "stale",
            CardState::Expired => "expired",
            CardState::Interrupted => "interrupted",
        }
    }

    fn parse(text: &str) -> Option<CardState> {
        [
            CardState::Pending,
            CardState::Running,
            CardState::Done,
            CardState::Failed,
            CardState::Stale,
            CardState::Expired,
            CardState::Interrupted,
        ]
        .into_iter()
        .find(|state| state.as_str() == text)
    }
}

/// The role a session needs for a card's request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CardRole {
    Operator,
    Admin,
}

impl From<Role> for CardRole {
    fn from(role: Role) -> Self {
        match role {
            Role::Operator => CardRole::Operator,
            Role::Admin => CardRole::Admin,
        }
    }
}

/// One request of a card, as approving it sends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CardRequest {
    /// The card tool that drafted it.
    pub tool: String,
    pub method: String,
    /// The path with its arguments filled in, and its query.
    pub uri: String,
    #[schema(value_type = Option<Object>)]
    pub body: Option<Map<String, Value>>,
    /// The role the route needs; `None` when any session may call it.
    pub role: Option<CardRole>,
    /// What the route does, from its documentation.
    pub description: String,
}

/// One value the card relies on, as the turn read it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct CardBasis {
    pub source_id: String,
    /// A JSON Pointer into the row.
    pub path: String,
    /// The cited JSON value, of any type.
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AssistantCard {
    /// 128 random bits in hex.
    pub id: String,
    pub state: CardState,
    pub created_at_ms: i64,
    /// Approving at or after this instant answers `card_expired`.
    pub expires_at_ms: i64,
    pub requests: Vec<CardRequest>,
    pub basis: Vec<CardBasis>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CardStepOutcome {
    /// The route answered 2xx.
    Applied,
    /// The route answered another status.
    Failed,
    /// Not sent, since an earlier request failed.
    Skipped,
    /// Sent or not, with no recorded answer: the process ended during it.
    Unknown,
}

/// How one request of an approved card ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CardStep {
    pub index: usize,
    pub outcome: CardStepOutcome,
    /// The route's status, for a request that was answered.
    pub status: Option<u16>,
    /// The route's error code, for a failed request.
    pub code: Option<String>,
    /// The route's answer, when it is a JSON object of at most 64 KiB.
    #[schema(value_type = Option<Object>)]
    pub body: Option<Map<String, Value>>,
}

impl CardStep {
    fn unsent(index: usize, outcome: CardStepOutcome) -> CardStep {
        CardStep {
            index,
            outcome,
            status: None,
            code: None,
            body: None,
        }
    }
}

/// What approving a card did.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct CardOutcome {
    pub card: AssistantCard,
    pub steps: Vec<CardStep>,
}

/// A request as stored: what is shown, and what approving checks against the current registry.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRequest {
    #[serde(flatten)]
    shown: CardRequest,
    /// The route's path in OpenAPI syntax.
    path: String,
    /// The route's path and query arguments.
    arguments: Map<String, Value>,
}

/// A basis citation as stored: the call to re-read and what it must still answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredBasis {
    tool: String,
    call: usize,
    arguments: Map<String, Value>,
    source_id: String,
    /// Canonical.
    path: String,
    value: Value,
    /// The outermost array element the citation crosses: the whole row for a list item's row,
    /// else the element at the first array index in the path. `None` when it crosses none.
    anchor: Option<Value>,
}

/// A card drafted during a turn, not yet stored.
#[derive(Debug, Clone)]
pub(crate) struct Draft {
    id: String,
    created_at_ms: i64,
    expires_at_ms: i64,
    requests: Vec<StoredRequest>,
    basis: Vec<StoredBasis>,
}

impl Draft {
    fn card(&self) -> AssistantCard {
        AssistantCard {
            id: self.id.clone(),
            state: CardState::Pending,
            created_at_ms: self.created_at_ms,
            expires_at_ms: self.expires_at_ms,
            requests: self.requests.iter().map(|r| r.shown.clone()).collect(),
            basis: shown_basis(&self.basis),
        }
    }
}

fn shown_basis(basis: &[StoredBasis]) -> Vec<CardBasis> {
    basis
        .iter()
        .map(|item| CardBasis {
            source_id: item.source_id.clone(),
            path: item.path.clone(),
            value: item.value.clone(),
        })
        .collect()
}

/// A card tool call: drafts a request into a new card, or into the card `card` names. Sends
/// nothing. Returns the card's id and the request's index in it.
pub(crate) fn propose(
    grant: &Grant,
    tool: &Tool,
    arguments: &Map<String, Value>,
    now_ms: i64,
) -> Result<(String, usize), CallError> {
    if has_confirmation(arguments) {
        return Err(CallError::ConfirmationRefused);
    }
    let basis = cited(&grant.results(), arguments.get("basis"))?;
    let route = tool.route_arguments(arguments);
    let request = StoredRequest {
        shown: CardRequest {
            tool: tool.name.clone(),
            method: tool.method.as_str().to_owned(),
            uri: tool.uri(&route)?,
            body: tool.card_body(arguments)?,
            role: tool.role.map(CardRole::from),
            description: tool.summary().to_owned(),
        },
        path: tool.path.clone(),
        arguments: route,
    };
    grant.with_drafts(|drafts| {
        let draft = match arguments.get("card") {
            None => {
                if drafts.len() >= MAX_CARDS_PER_TURN {
                    return Err(CallError::CardLimit);
                }
                let expires_at_ms = now_ms.saturating_add(
                    i64::try_from(CARD_TTL.as_millis()).expect("the TTL fits in i64"),
                );
                drafts.push(Draft {
                    id: crate::turn::new_id(),
                    created_at_ms: now_ms,
                    expires_at_ms,
                    requests: Vec::new(),
                    basis: Vec::new(),
                });
                drafts.last_mut().expect("just pushed")
            }
            Some(card) => drafts
                .iter_mut()
                .find(|draft| card.as_str() == Some(draft.id.as_str()))
                .ok_or(CallError::UnknownCard)?,
        };
        if draft.requests.len() >= MAX_REQUESTS_PER_CARD {
            return Err(CallError::CardRequestLimit);
        }
        let mut merged = draft.basis.clone();
        for item in basis {
            let known = merged
                .iter()
                .any(|kept| kept.source_id == item.source_id && kept.path == item.path);
            if !known {
                merged.push(item);
            }
        }
        if merged.len() > MAX_BASIS_PER_CARD {
            return Err(CallError::InvalidBasis);
        }
        draft.basis = merged;
        draft.requests.push(request);
        Ok((draft.id.clone(), draft.requests.len() - 1))
    })
}

/// Drafts a new card of one request whose body the server built, with no basis: the body is
/// the whole of the change, and the route's own check judges it at approval. The card limits,
/// the role and the card tool check hold as for a model's card call. Returns the card's id.
pub(crate) fn draft_built(
    grant: &Grant,
    tool: &Tool,
    body: Map<String, Value>,
    now_ms: i64,
) -> Result<String, CallError> {
    if tool.kind != ToolKind::Proposal || !tool.reached_by(grant.role) {
        return Err(CallError::UnknownTool);
    }
    if has_confirmation(&body) {
        return Err(CallError::ConfirmationRefused);
    }
    let arguments = Map::new();
    let request = StoredRequest {
        shown: CardRequest {
            tool: tool.name.clone(),
            method: tool.method.as_str().to_owned(),
            uri: tool.uri(&arguments)?,
            body: Some(body),
            role: tool.role.map(CardRole::from),
            description: tool.summary().to_owned(),
        },
        path: tool.path.clone(),
        arguments,
    };
    grant.with_drafts(|drafts| {
        if drafts.len() >= MAX_CARDS_PER_TURN {
            return Err(CallError::CardLimit);
        }
        let id = crate::turn::new_id();
        drafts.push(Draft {
            id: id.clone(),
            created_at_ms: now_ms,
            expires_at_ms: now_ms
                .saturating_add(i64::try_from(CARD_TTL.as_millis()).expect("the TTL fits in i64")),
            requests: vec![request],
            basis: Vec::new(),
        });
        Ok(id)
    })
}

/// Whether any key of `fields`, at any depth through objects and arrays, names a confirmation.
fn has_confirmation(fields: &Map<String, Value>) -> bool {
    fields
        .iter()
        .any(|(key, value)| is_confirmation(key) || value_has_confirmation(value))
}

fn value_has_confirmation(value: &Value) -> bool {
    match value {
        Value::Object(fields) => has_confirmation(fields),
        Value::Array(items) => items.iter().any(value_has_confirmation),
        _ => false,
    }
}

/// The basis a card call cites, each item resolved against the rows this turn's calls returned.
/// A turn row (the screen, a period, the clock) is never a basis.
fn cited(calls: &[ToolRows], basis: Option<&Value>) -> Result<Vec<StoredBasis>, CallError> {
    let items = basis
        .and_then(Value::as_array)
        .filter(|items| (1..=MAX_BASIS_PER_CARD).contains(&items.len()))
        .ok_or(CallError::InvalidBasis)?;
    items
        .iter()
        .map(|item| {
            let fields = item.as_object().filter(|fields| fields.len() == 2);
            let source_id = fields.and_then(|f| f.get("source_id")?.as_str());
            let path = fields.and_then(|f| f.get("path")?.as_str());
            let (Some(source_id), Some(path)) = (source_id, path) else {
                return Err(CallError::InvalidBasis);
            };
            let call = calls
                .iter()
                .find(|call| row_of(call, source_id).is_some())
                .ok_or(CallError::InvalidBasis)?;
            let segments = parse_pointer(path)
                .filter(|segments| !segments.is_empty())
                .ok_or(CallError::InvalidBasis)?;
            let (value, anchor) =
                pointed(call, source_id, &segments).ok_or(CallError::InvalidBasis)?;
            Ok(StoredBasis {
                tool: call.tool.clone(),
                call: call.call,
                arguments: call.arguments.clone(),
                source_id: source_id.to_owned(),
                path: canonical_pointer(&segments),
                value,
                anchor,
            })
        })
        .collect()
}

/// The fields of the row `source_id` names among a call's rows.
fn row_of<'a>(call: &'a ToolRows, source_id: &str) -> Option<&'a Map<String, Value>> {
    call.rows
        .iter()
        .find(|row| row.source_id == source_id)
        .map(|row| &row.fields)
}

/// The value at `segments` in row `source_id` of `call`, and its anchor.
fn pointed(
    call: &ToolRows,
    source_id: &str,
    segments: &[String],
) -> Option<(Value, Option<Value>)> {
    let fields = row_of(call, source_id)?;
    let list_item = source_id != format!("{}#{}", call.tool, call.call);
    let mut anchor = list_item.then(|| Value::Object(fields.clone()));
    let (first, rest) = segments.split_first()?;
    let mut value = fields.get(first)?;
    for segment in rest {
        value = match value {
            Value::Object(object) => object.get(segment)?,
            Value::Array(items) => {
                let item = items.get(array_index(segment)?)?;
                anchor.get_or_insert_with(|| item.clone());
                item
            }
            _ => return None,
        };
    }
    Some((value.clone(), anchor))
}

/// SHA-256 over each basis item's source id, path, value, and anchor.
fn basis_hash(basis: &[StoredBasis]) -> String {
    let items: Vec<Value> = basis
        .iter()
        .map(|item| json!([item.source_id, item.path, item.value, item.anchor]))
        .collect();
    hex::encode(Sha256::digest(Value::Array(items).to_string().as_bytes()))
}

/// Why a basis no longer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    /// The cited value, its list item, its row, or its path changed.
    Changed,
    /// The cited read failed or is no longer a `Read` tool.
    Unreadable,
}

impl StaleReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            StaleReason::Changed => "changed",
            StaleReason::Unreadable => "unreadable",
        }
    }
}

impl Assistant {
    /// Once per process, before the first card is read or written: a card still `running` was
    /// cut off by the end of the last process and becomes `interrupted`, and cards that ended
    /// more than 30 days ago are deleted.
    async fn cards_ready(&self) -> Result<(), AssistantError> {
        let store = self.inner.store.clone();
        let cutoff = now_ms((self.inner.clock)())
            .saturating_sub(i64::try_from(RETENTION.as_millis()).expect("fits in i64"));
        self.inner
            .cards_ready
            .get_or_try_init(|| async move {
                store
                    .write(Durability::Critical, move |tx| {
                        recover(tx, cutoff).map_err(StoreError::from)
                    })
                    .await
                    .map_err(AssistantError::from)
            })
            .await
            .map(|_| ())
    }

    /// Stores a successful turn's drafts, as pending cards of `user_id`.
    pub(crate) async fn store_drafts(
        &self,
        user_id: i64,
        drafts: Vec<Draft>,
    ) -> Result<Vec<AssistantCard>, AssistantError> {
        if drafts.is_empty() {
            return Ok(Vec::new());
        }
        self.cards_ready().await?;
        let cards = drafts.iter().map(Draft::card).collect();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                for draft in &drafts {
                    insert(tx, user_id, draft).map_err(StoreError::from)?;
                }
                Ok::<_, StoreError>(())
            })
            .await?;
        Ok(cards)
    }

    /// The owner approves card `id`, as the session `session`.
    pub(crate) async fn approve(
        &self,
        user_id: i64,
        session: Secret,
        id: &str,
    ) -> Result<CardOutcome, AssistantError> {
        self.cards_ready().await?;
        let now = now_ms((self.inner.clock)());
        let card = self
            .load(user_id, id)
            .await?
            .ok_or(AssistantError::CardNotFound)?;
        self.refuse_unless_pending(&card, now).await?;
        self.check_routes(&card.requests)?;
        if let Some((item, reason)) = self.stale_item(&card.basis, &session).await {
            self.set_state(&card.id, CardState::Pending, CardState::Stale)
                .await?;
            return Err(AssistantError::CardStale {
                source_id: item.source_id.clone(),
                path: item.path.clone(),
                reason,
            });
        }
        if !self.claim(&card.id, user_id, now).await? {
            let card = self
                .load(user_id, id)
                .await?
                .ok_or(AssistantError::CardNotFound)?;
            self.refuse_unless_pending(&card, now).await?;
            return Err(AssistantError::CardNotPending(card.state));
        }
        let run = tokio::spawn(run(self.clone(), card.clone(), session));
        self.settle(card, run).await
    }

    /// The answer once the card's task ends. A task that panicked leaves the card
    /// `interrupted`, never `running`.
    async fn settle(
        &self,
        card: Card,
        run: tokio::task::JoinHandle<Result<CardOutcome, AssistantError>>,
    ) -> Result<CardOutcome, AssistantError> {
        match run.await {
            Ok(outcome) => outcome,
            Err(failure) => {
                tracing::error!(%failure, card = %card.id, "approval card task ended");
                let total = card.requests.len();
                let id = card.id.clone();
                self.inner
                    .store
                    .write(Durability::Critical, move |tx| {
                        interrupt(tx, &id, total).map_err(StoreError::from)
                    })
                    .await?;
                Err(AssistantError::Internal)
            }
        }
    }

    async fn refuse_unless_pending(&self, card: &Card, now: i64) -> Result<(), AssistantError> {
        if card.state != CardState::Pending {
            return Err(AssistantError::CardNotPending(card.state));
        }
        if now >= card.expires_at_ms {
            self.set_state(&card.id, CardState::Pending, CardState::Expired)
                .await?;
            return Err(AssistantError::CardExpired);
        }
        Ok(())
    }

    /// Every request's tool must still be a card tool for the same route, before any is sent.
    fn check_routes(&self, requests: &[StoredRequest]) -> Result<(), AssistantError> {
        let registry = self.inner.toolbox.get().map(|toolbox| &toolbox.registry);
        for request in requests {
            let tool = registry.and_then(|registry| registry.get(&request.shown.tool));
            let same = tool.is_some_and(|tool| {
                tool.kind == ToolKind::Proposal
                    && tool.method.as_str() == request.shown.method
                    && tool.path == request.path
                    && tool.uri(&request.arguments).ok().as_ref() == Some(&request.shown.uri)
            });
            let confirms = has_confirmation(&request.arguments)
                || request.shown.body.as_ref().is_some_and(has_confirmation);
            if !same || confirms {
                return Err(AssistantError::CardRouteUnavailable(
                    request.shown.tool.clone(),
                ));
            }
        }
        Ok(())
    }

    /// The first basis item that no longer holds, re-reading each cited call once as the
    /// approver. Unknown is stale.
    async fn stale_item<'a>(
        &self,
        basis: &'a [StoredBasis],
        session: &Secret,
    ) -> Option<(&'a StoredBasis, StaleReason)> {
        let mut reads: HashMap<usize, Option<ToolRows>> = HashMap::new();
        for item in basis {
            if let Entry::Vacant(slot) = reads.entry(item.call) {
                slot.insert(self.reread(item, session).await);
            }
            let Some(rows) = &reads[&item.call] else {
                return Some((item, StaleReason::Unreadable));
            };
            let segments = parse_pointer(&item.path).unwrap_or_default();
            let holds = pointed(rows, &item.source_id, &segments)
                .is_some_and(|(value, anchor)| value == item.value && anchor == item.anchor);
            if !holds {
                return Some((item, StaleReason::Changed));
            }
        }
        None
    }

    async fn reread(&self, item: &StoredBasis, session: &Secret) -> Option<ToolRows> {
        let toolbox = self.inner.toolbox.get()?;
        let tool = toolbox
            .registry
            .get(&item.tool)
            .filter(|tool| tool.kind == ToolKind::Read)?;
        let body = toolbox.read(tool, &item.arguments, session).await.ok()?;
        Some(ToolRows::of(
            &item.tool,
            item.call,
            item.arguments.clone(),
            0,
            body,
        ))
    }

    async fn load(&self, user_id: i64, id: &str) -> Result<Option<Card>, AssistantError> {
        let id = id.to_owned();
        Ok(self
            .inner
            .store
            .read(move |conn| load(conn, user_id, &id).map_err(StoreError::from))
            .await?)
    }

    async fn set_state(
        &self,
        id: &str,
        from: CardState,
        to: CardState,
    ) -> Result<(), AssistantError> {
        let id = id.to_owned();
        self.inner
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "UPDATE assistant_cards SET state = ?1 WHERE id = ?2 AND state = ?3",
                    params![to.as_str(), id, from.as_str()],
                )
                .map_err(StoreError::from)
            })
            .await?;
        Ok(())
    }

    /// Whether this approve is the one that runs the card.
    async fn claim(&self, id: &str, user_id: i64, now: i64) -> Result<bool, AssistantError> {
        let id = id.to_owned();
        let claimed = self
            .inner
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "UPDATE assistant_cards SET state = 'running', results_json = '[]' \
                     WHERE id = ?1 AND user_id = ?2 AND state = 'pending' AND expires_at_ms > ?3",
                    params![id, user_id, now],
                )
                .map_err(StoreError::from)
            })
            .await?;
        Ok(claimed == 1)
    }

    /// Records the steps so far, and the end state once there is one.
    async fn record(
        &self,
        id: &str,
        steps: &[CardStep],
        end: Option<CardState>,
    ) -> Result<(), AssistantError> {
        let id = id.to_owned();
        let results = serde_json::to_string(steps).expect("steps serialize");
        self.inner
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "UPDATE assistant_cards SET results_json = ?1, state = COALESCE(?2, state) \
                     WHERE id = ?3 AND state = 'running'",
                    params![results, end.map(CardState::as_str), id],
                )
                .map_err(StoreError::from)
            })
            .await?;
        Ok(())
    }
}

/// Sends a claimed card's requests in order, recording each step as it ends. Spawned, so it runs
/// to the end whatever the approving client does.
async fn run(
    assistant: Assistant,
    card: Card,
    session: Secret,
) -> Result<CardOutcome, AssistantError> {
    let toolbox = assistant
        .inner
        .toolbox
        .get()
        .ok_or(AssistantError::Internal)?;
    let total = card.requests.len();
    let mut steps = Vec::with_capacity(total);
    let mut end = CardState::Done;
    for (index, request) in card.requests.iter().enumerate() {
        let method = Method::from_bytes(request.shown.method.as_bytes())
            .map_err(|_| AssistantError::Internal)?;
        let sent = toolbox
            .send(
                &method,
                &request.shown.uri,
                request.shown.body.as_ref(),
                &session,
            )
            .await;
        let step = step(index, sent.status, sent.body);
        let failed = step.outcome == CardStepOutcome::Failed;
        steps.push(step);
        if failed {
            end = CardState::Failed;
            steps.extend((index + 1..total).map(|i| CardStep::unsent(i, CardStepOutcome::Skipped)));
        }
        let finished = failed || index + 1 == total;
        assistant
            .record(&card.id, &steps, finished.then_some(end))
            .await?;
        if finished {
            break;
        }
    }
    Ok(CardOutcome {
        card: AssistantCard {
            state: end,
            ..card.shown()
        },
        steps,
    })
}

fn step(index: usize, status: Option<u16>, body: Option<Value>) -> CardStep {
    let applied = status.is_some_and(|status| (200..300).contains(&status));
    let code = (!applied)
        .then(|| body.as_ref()?.get("code")?.as_str().map(str::to_owned))
        .flatten();
    let body = match body {
        Some(Value::Object(body))
            if serde_json::to_vec(&body).map_or(0, |bytes| bytes.len()) <= MAX_STEP_BODY_BYTES =>
        {
            Some(body)
        }
        _ => None,
    };
    CardStep {
        index,
        outcome: if applied {
            CardStepOutcome::Applied
        } else {
            CardStepOutcome::Failed
        },
        status,
        code,
        body,
    }
}

/// A stored card.
#[derive(Debug, Clone)]
struct Card {
    id: String,
    state: CardState,
    created_at_ms: i64,
    expires_at_ms: i64,
    requests: Vec<StoredRequest>,
    basis: Vec<StoredBasis>,
}

impl Card {
    fn shown(&self) -> AssistantCard {
        AssistantCard {
            id: self.id.clone(),
            state: self.state,
            created_at_ms: self.created_at_ms,
            expires_at_ms: self.expires_at_ms,
            requests: self.requests.iter().map(|r| r.shown.clone()).collect(),
            basis: shown_basis(&self.basis),
        }
    }
}

fn corrupt(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(error))
}

fn insert(tx: &rusqlite::Transaction<'_>, user_id: i64, draft: &Draft) -> rusqlite::Result<()> {
    let requests = serde_json::to_string(&draft.requests).map_err(corrupt)?;
    let basis = serde_json::to_string(&draft.basis).map_err(corrupt)?;
    tx.execute(
        "INSERT INTO assistant_cards \
         (id, user_id, requests_json, basis_json, basis_hash, state, created_at_ms, expires_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7)",
        params![
            draft.id,
            user_id,
            requests,
            basis,
            basis_hash(&draft.basis),
            draft.created_at_ms,
            draft.expires_at_ms,
        ],
    )?;
    Ok(())
}

fn load(conn: &rusqlite::Connection, user_id: i64, id: &str) -> rusqlite::Result<Option<Card>> {
    let row = conn
        .query_row(
            "SELECT state, created_at_ms, expires_at_ms, requests_json, basis_json \
             FROM assistant_cards WHERE id = ?1 AND user_id = ?2",
            params![id, user_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((state, created_at_ms, expires_at_ms, requests, basis)) = row else {
        return Ok(None);
    };
    let state = CardState::parse(&state).ok_or_else(|| {
        rusqlite::Error::InvalidColumnType(0, "state".to_owned(), rusqlite::types::Type::Text)
    })?;
    Ok(Some(Card {
        id: id.to_owned(),
        state,
        created_at_ms,
        expires_at_ms,
        requests: serde_json::from_str(&requests).map_err(corrupt)?,
        basis: serde_json::from_str(&basis).map_err(corrupt)?,
    }))
}

/// The steps of a card cut off while it ran: those recorded, then `unknown` for the one that
/// was running, then `skipped`.
fn interrupted_steps(mut steps: Vec<CardStep>, total: usize) -> Vec<CardStep> {
    let recorded = steps.len();
    if recorded < total {
        steps.push(CardStep::unsent(recorded, CardStepOutcome::Unknown));
        steps.extend((recorded + 1..total).map(|i| CardStep::unsent(i, CardStepOutcome::Skipped)));
    }
    steps
}

/// Marks a `running` card `interrupted`, with its steps as [`interrupted_steps`] says.
fn interrupt(tx: &rusqlite::Transaction<'_>, id: &str, total: usize) -> rusqlite::Result<()> {
    let results: Option<Option<String>> = tx
        .query_row(
            "SELECT results_json FROM assistant_cards WHERE id = ?1 AND state = 'running'",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(results) = results else {
        return Ok(());
    };
    let recorded: Vec<CardStep> = match results {
        Some(text) => serde_json::from_str(&text).map_err(corrupt)?,
        None => Vec::new(),
    };
    let steps = serde_json::to_string(&interrupted_steps(recorded, total)).map_err(corrupt)?;
    tx.execute(
        "UPDATE assistant_cards SET state = 'interrupted', results_json = ?1 \
         WHERE id = ?2 AND state = 'running'",
        params![steps, id],
    )?;
    Ok(())
}

fn recover(tx: &rusqlite::Transaction<'_>, cutoff_ms: i64) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM assistant_cards WHERE state <> 'running' AND created_at_ms < ?1",
        [cutoff_ms],
    )?;
    let running: Vec<(String, String)> = tx
        .prepare("SELECT id, requests_json FROM assistant_cards WHERE state = 'running'")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, requests) in running {
        let total = serde_json::from_str::<Vec<Value>>(&requests)
            .map_err(corrupt)?
            .len();
        interrupt(tx, &id, total)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(body: Value) -> ToolRows {
        ToolRows::of("ops_get_view", 2, Map::new(), 7, body)
    }

    fn segments(path: &str) -> Vec<String> {
        parse_pointer(path).unwrap()
    }

    #[test]
    fn a_cited_value_changed_by_any_amount_is_stale() {
        let before = rows(json!({ "limits": { "max_alt_m": 120.0 } }));
        let after = rows(json!({ "limits": { "max_alt_m": 120.000_001 } }));
        let at = segments("/limits/max_alt_m");
        let (value, anchor) = pointed(&before, "ops_get_view#2", &at).unwrap();
        assert_eq!(anchor, None, "no array on the way");
        assert_ne!(pointed(&after, "ops_get_view#2", &at).unwrap().0, value);
        assert_eq!(pointed(&before, "ops_get_view#2", &at).unwrap().0, value);
    }

    #[test]
    fn the_anchor_is_the_outermost_array_element() {
        let call = rows(json!({ "list": { "params": [
            { "name": "A", "v": [1, 2] }, { "name": "B", "v": [3, 4] },
        ] } }));
        let (value, anchor) =
            pointed(&call, "ops_get_view#2", &segments("/list/params/1/v/0")).unwrap();
        assert_eq!(value, json!(3));
        assert_eq!(anchor, Some(json!({ "name": "B", "v": [3, 4] })));

        let listed = rows(json!({ "vehicles": [{ "id": 2, "armed": false }] }));
        let (_, anchor) =
            pointed(&listed, "ops_get_view#2/vehicles/0", &segments("/armed")).unwrap();
        assert_eq!(
            anchor,
            Some(json!({ "id": 2, "armed": false })),
            "a list item's row is its own anchor"
        );
    }

    #[test]
    fn confirmations_are_found_at_any_depth() {
        let found = |value: Value| has_confirmation(value.as_object().unwrap());
        assert!(found(json!({ "confirm": false })));
        assert!(found(json!({ "a": [{ "b": { "confirm_x": 1 } }] })));
        assert!(found(json!({ "a": [[{ "confirm": true }]] })));
        assert!(found(json!({ "a": [{ "b": [[[{ "confirm_x": 1 }]]] }] })));
        assert!(!found(json!({ "confirmed": true, "name": "confirm_x" })));
    }

    #[test]
    fn an_interrupted_card_keeps_what_it_recorded() {
        let applied = CardStep {
            index: 0,
            outcome: CardStepOutcome::Applied,
            status: Some(200),
            code: None,
            body: None,
        };
        let steps = interrupted_steps(vec![applied.clone()], 3);
        let outcomes: Vec<CardStepOutcome> = steps.iter().map(|step| step.outcome).collect();
        assert_eq!(
            outcomes,
            [
                CardStepOutcome::Applied,
                CardStepOutcome::Unknown,
                CardStepOutcome::Skipped
            ]
        );
        assert_eq!(steps[2].index, 2);
        assert_eq!(interrupted_steps(vec![applied], 1).len(), 1);
    }

    struct Silent;

    impl crate::Provider for Silent {
        fn status<'a>(
            &'a self,
            _: Option<&'a Secret>,
        ) -> crate::BoxFuture<'a, crate::ProviderStatus> {
            Box::pin(async { crate::ProviderStatus::Unreachable })
        }

        fn answer<'a>(
            &'a self,
            _: crate::ProviderRequest,
            _: Option<Secret>,
        ) -> crate::BoxFuture<'a, Result<crate::ProviderAnswer, crate::ProviderFailure>> {
            Box::pin(async { Err(crate::ProviderFailure::Unreachable) })
        }
    }

    const NOW_MS: i64 = 1_793_163_780_000;

    async fn assistant(dir: &std::path::Path) -> Assistant {
        let store = simi_store::Store::open(&dir.join("gcs.db")).unwrap();
        store.migrate(&[crate::MIGRATIONS]).await.unwrap();
        let secrets = simi_secrets::Secrets::open(dir.join("gcs-secrets.json")).unwrap();
        let silent: std::sync::Arc<dyn crate::Provider> = std::sync::Arc::new(Silent);
        Assistant::new(
            store,
            secrets,
            crate::Providers {
                claude_code: std::sync::Arc::clone(&silent),
                codex: silent,
            },
            std::sync::Arc::new(|| {
                std::time::SystemTime::UNIX_EPOCH
                    + Duration::from_millis(u64::try_from(NOW_MS).unwrap())
            }),
        )
    }

    fn request(name: &str) -> StoredRequest {
        StoredRequest {
            shown: CardRequest {
                tool: "ops_put_param".to_owned(),
                method: "PUT".to_owned(),
                uri: format!("/api/ops/v1/params/{name}"),
                body: Some(Map::from_iter([("value".to_owned(), json!(1.0))])),
                role: Some(CardRole::Operator),
                description: "Write one parameter.".to_owned(),
            },
            path: "/api/ops/v1/params/{name}".to_owned(),
            arguments: Map::from_iter([("name".to_owned(), json!(name))]),
        }
    }

    /// Stores a card of `requests` as `state`, created at `created_at_ms`, with `results`.
    async fn stored(
        assistant: &Assistant,
        id: &str,
        state: CardState,
        created_at_ms: i64,
        requests: usize,
        results: Option<Vec<CardStep>>,
    ) -> Card {
        let draft = Draft {
            id: id.to_owned(),
            created_at_ms,
            expires_at_ms: created_at_ms + 900_000,
            requests: (0..requests).map(|i| request(&format!("P{i}"))).collect(),
            basis: Vec::new(),
        };
        let row = draft.clone();
        let results = results.map(|steps| serde_json::to_string(&steps).unwrap());
        assistant
            .inner
            .store
            .write(Durability::Critical, move |tx| {
                insert(tx, 2, &row)?;
                tx.execute(
                    "UPDATE assistant_cards SET state = ?1, results_json = ?2 WHERE id = ?3",
                    params![state.as_str(), results, row.id],
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
        Card {
            id: draft.id,
            state,
            created_at_ms,
            expires_at_ms: draft.expires_at_ms,
            requests: draft.requests,
            basis: draft.basis,
        }
    }

    async fn row(assistant: &Assistant, id: &str) -> Option<(String, Option<String>)> {
        let id = id.to_owned();
        assistant
            .inner
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT state, results_json FROM assistant_cards WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)
            })
            .await
            .unwrap()
    }

    fn applied(index: usize) -> CardStep {
        CardStep {
            index,
            outcome: CardStepOutcome::Applied,
            status: Some(200),
            code: None,
            body: None,
        }
    }

    #[tokio::test]
    async fn a_panicking_card_ends_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let assistant = assistant(dir.path()).await;
        let card = stored(
            &assistant,
            "c1",
            CardState::Running,
            NOW_MS,
            3,
            Some(vec![applied(0)]),
        )
        .await;

        let run = tokio::spawn(async { panic!("a card task panics") });
        let failure = assistant.settle(card, run).await.unwrap_err();
        assert!(matches!(failure, AssistantError::Internal), "{failure:?}");
        let (state, results) = row(&assistant, "c1").await.unwrap();
        assert_eq!(
            state, "interrupted",
            "never running while the process lives"
        );
        let steps: Vec<CardStep> = serde_json::from_str(&results.unwrap()).unwrap();
        let outcomes: Vec<CardStepOutcome> = steps.iter().map(|step| step.outcome).collect();
        assert_eq!(
            outcomes,
            [
                CardStepOutcome::Applied,
                CardStepOutcome::Unknown,
                CardStepOutcome::Skipped
            ]
        );
    }

    #[tokio::test]
    async fn recovery_prunes_cards_that_ended_30_days_ago() {
        let dir = tempfile::tempdir().unwrap();
        let assistant = assistant(dir.path()).await;
        let day = 24 * 60 * 60 * 1000;
        stored(
            &assistant,
            "old",
            CardState::Done,
            NOW_MS - 31 * day,
            1,
            None,
        )
        .await;
        stored(
            &assistant,
            "recent",
            CardState::Failed,
            NOW_MS - 29 * day,
            1,
            None,
        )
        .await;
        stored(
            &assistant,
            "cut",
            CardState::Running,
            NOW_MS - 31 * day,
            2,
            None,
        )
        .await;

        assistant.cards_ready().await.unwrap();
        assert_eq!(row(&assistant, "old").await, None);
        assert_eq!(
            row(&assistant, "recent").await.unwrap().0,
            "failed",
            "kept for 30 days"
        );
        let (state, results) = row(&assistant, "cut").await.unwrap();
        assert_eq!(
            state, "interrupted",
            "a cut-off card is never pruned unseen"
        );
        let steps: Vec<CardStep> = serde_json::from_str(&results.unwrap()).unwrap();
        assert_eq!(steps[0].outcome, CardStepOutcome::Unknown);

        stored(&assistant, "later", CardState::Running, NOW_MS, 1, None).await;
        assistant.cards_ready().await.unwrap();
        assert_eq!(
            row(&assistant, "later").await.unwrap().0,
            "running",
            "recovery runs once per process"
        );
    }

    #[test]
    fn a_stored_request_round_trips() {
        let request = request("A");
        let text = serde_json::to_string(&request).unwrap();
        let back: StoredRequest = serde_json::from_str(&text).unwrap();
        assert_eq!(back.shown, request.shown);
        assert_eq!(
            (back.path, back.arguments),
            (request.path, request.arguments)
        );
        let shown: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(shown["role"], "operator");
    }

    #[test]
    fn a_step_keeps_at_most_64_kib_of_its_body() {
        let small = step(0, Some(409), Some(json!({ "code": "vehicle_armed" })));
        assert_eq!(small.outcome, CardStepOutcome::Failed);
        assert_eq!(small.code.as_deref(), Some("vehicle_armed"));
        assert!(small.body.is_some());
        let huge = step(
            1,
            Some(200),
            Some(json!({ "text": "x".repeat(MAX_STEP_BODY_BYTES) })),
        );
        assert_eq!(huge.outcome, CardStepOutcome::Applied);
        assert_eq!((huge.code, huge.body), (None, None));
    }
}
