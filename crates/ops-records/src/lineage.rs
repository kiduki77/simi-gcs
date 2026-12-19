//! `GET /lineage/{kind}/{id}` (spec REC-26): one record's ancestors nearest first, the edges
//! between them, its direct children, and what could not be resolved.
//!
//! Recorded edges come from `simi_store::lineage`. A sortie's parent plan is derived when read,
//! the way an export resolves it: an own sortie asks the [`ContextPort`], an imported one reads
//! the plan its archive carried. The walk alternates one recursive query over the recorded edges
//! with the derivation of each sortie it newly listed. A parent this GCS does not hold is named in
//! `unresolved` and the walk does not continue from it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use ops_api::lineage::{LineageNode, MissionRevision, Relation, Sortie};
use record_api::archive::{ContextPart, ContextStatus, FlownPlan};
use serde::Serialize;
use simi_store::lineage::{self as stored, NodeKey, StoredEdge};
use simi_store::rusqlite::{Connection, OptionalExtension, params};
use simi_store::{Store, StoreError};
use utoipa::ToSchema;

use crate::RecordsError;
use crate::archive_io::{
    ContextPort, FlownPlanAnswer, FlownUpload, own_flown_plan, own_flown_upload,
};
use crate::index::{self, DeviceId, SortieId, SortieIndexRow, SortieKey};

/// Hops from the asked node. A reinspection round adds two, so eight rounds fit.
const DEPTH_CAP: u8 = 16;
/// Ancestors listed at most, which bounds a diamond's fan-in.
const NODE_CAP: usize = 256;
/// Children listed at most, newest first.
const CHILDREN_CAP: usize = 200;

#[derive(Clone)]
pub(crate) struct Lineage {
    pub(crate) store: Store,
    pub(crate) context: Arc<dyn ContextPort>,
}

/// One record's lineage.
#[derive(Debug, Serialize, ToSchema)]
pub struct LineageTrace {
    pub node: TraceNode,
    /// Whether the archive holds a sortie node. `null` for a mission revision.
    pub held: Option<bool>,
    /// Held ancestors, nearest first, each once at its least depth.
    pub ancestors: Vec<Ancestor>,
    /// The depth cap (16) or the node cap (256) cut the walk.
    pub truncated: bool,
    /// The edges among the node and its ancestors.
    pub edges: Vec<TraceEdge>,
    /// Recorded direct children, newest first.
    pub children: Vec<Child>,
    /// More than 200 children were recorded.
    pub children_truncated: bool,
    /// Nodes whose parent this GCS cannot name, with the reason.
    pub unresolved: Vec<Unresolved>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TraceNode {
    Sortie {
        device_id: String,
        sortie_id: String,
    },
    MissionRevision {
        mission_key: String,
        revision: u32,
    },
}

impl From<&LineageNode> for TraceNode {
    fn from(node: &LineageNode) -> Self {
        match node {
            LineageNode::Sortie(sortie) => TraceNode::Sortie {
                device_id: sortie.device_id().to_owned(),
                sortie_id: sortie.sortie_id().to_owned(),
            },
            LineageNode::MissionRevision(revision) => TraceNode::MissionRevision {
                mission_key: revision.key().to_owned(),
                revision: revision.revision().get(),
            },
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Ancestor {
    pub node: TraceNode,
    pub depth: u8,
}

/// `reinspects`: a mission revision planned from a sortie, recorded. `flew`: the revision a
/// sortie flew, derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TraceRelation {
    Reinspects,
    Flew,
}

impl From<Relation> for TraceRelation {
    fn from(relation: Relation) -> Self {
        match relation {
            Relation::Reinspects => TraceRelation::Reinspects,
            Relation::Flew => TraceRelation::Flew,
        }
    }
}

/// `recorded`: the producer stored the edge. `upload_record`: the plan uploaded to this GCS's
/// own vehicle. `archive`: the plan an archive this GCS signed carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EdgeBasis {
    Recorded,
    UploadRecord,
    Archive,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TraceEdge {
    pub child: TraceNode,
    pub parent: TraceNode,
    pub relation: TraceRelation,
    pub basis: EdgeBasis,
    /// When the producer recorded it. `null` for a derived edge.
    pub recorded_at_ms: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Child {
    pub node: TraceNode,
    pub relation: TraceRelation,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Unresolved {
    pub node: TraceNode,
    pub reason: UnresolvedReason,
}

/// `flown_plan_unavailable`: no one could say which plan the sortie flew. `plan_source_unknown`:
/// the flown plan names no library revision. `plan_not_held`: the plan is another GCS's.
/// `sortie_not_held`: the archive does not hold the sortie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedReason {
    FlownPlanUnavailable,
    PlanSourceUnknown,
    PlanNotHeld,
    SortieNotHeld,
}

#[utoipa::path(get, path = "/lineage/{kind}/{id}",
    params(
        ("kind" = String, Path, description = "`mission_revision` or `sortie`"),
        ("id" = String, Path, description = "`<mission_key>.<revision>` or `<device_id>.<sortie_id>`"),
    ),
    responses(
        (status = 200, body = LineageTrace),
        (status = 422, description = "invalid_lineage_node"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn get_lineage(
    State(lineage): State<Lineage>,
    Path((kind, id)): Path<(String, String)>,
) -> Result<Json<LineageTrace>, RecordsError> {
    let Some(root) = LineageNode::parse(&kind, &id) else {
        return Err(RecordsError::InvalidLineageNode { kind, id });
    };
    Ok(Json(trace(&lineage, root).await?))
}

/// A store read failed, or a stored row holds what this build does not read. The answer would be
/// a guess, so there is none.
pub(crate) struct Unreadable;

impl From<StoreError> for Unreadable {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "lineage read failed");
        Unreadable
    }
}

impl From<Unreadable> for RecordsError {
    fn from(_: Unreadable) -> Self {
        RecordsError::RecordsUnavailable
    }
}

async fn trace(lineage: &Lineage, root: LineageNode) -> Result<LineageTrace, Unreadable> {
    let first = root.clone();
    let (mut walk, (children, children_truncated), held, mut pending) = lineage
        .store
        .read(move |conn| {
            let children = children_of(conn, &first)?;
            let mut walk = Walk::new(first.clone());
            let mut pending = Vec::new();
            let held = match &first {
                LineageNode::MissionRevision(_) => None,
                LineageNode::Sortie(sortie) => {
                    let plan = held_sortie(conn, sortie)?;
                    let held = plan.is_some();
                    match plan {
                        Some(plan) => pending.push(Pending {
                            sortie: sortie.clone(),
                            depth: 0,
                            plan,
                        }),
                        None => {
                            walk.unresolved
                                .insert(first.clone(), UnresolvedReason::SortieNotHeld);
                        }
                    }
                    Some(held)
                }
            };
            if held != Some(false) {
                pending.extend(read_pass(conn, &mut walk, vec![(first, 0)])?);
            }
            Ok::<_, Unreadable>((walk, children, held, pending))
        })
        .await?;

    while !pending.is_empty() {
        let mut frontier = Vec::new();
        for Pending {
            sortie,
            depth,
            plan,
        } in pending
        {
            let child = LineageNode::Sortie(sortie);
            match derive(lineage.context.as_ref(), plan).await {
                Derived::Nothing => {}
                Derived::Unresolved(reason) => {
                    walk.unresolved.insert(child, reason);
                }
                Derived::Parent(revision, basis) => {
                    let parent = LineageNode::MissionRevision(revision);
                    let edge = EdgeRow {
                        child,
                        parent: parent.clone(),
                        relation: Relation::Flew,
                        basis,
                        recorded_at_ms: None,
                    };
                    match walk.place(&parent, depth + 1) {
                        Place::Known => {
                            walk.edges.insert(edge);
                        }
                        Place::Skipped => {}
                        Place::New => {
                            walk.list(parent.clone(), depth + 1);
                            walk.edges.insert(edge);
                            frontier.push((parent, depth + 1));
                        }
                    }
                }
            }
        }
        if frontier.is_empty() {
            break;
        }
        (walk, pending) = lineage
            .store
            .read(move |conn| {
                let mut walk = walk;
                let pending = read_pass(conn, &mut walk, frontier)?;
                Ok::<_, Unreadable>((walk, pending))
            })
            .await?;
    }

    Ok(walk.into_trace(held, children, children_truncated))
}

/// The trace so far.
struct Walk {
    root: LineageNode,
    /// The root at depth 0 and every listed ancestor at its depth.
    listed: HashMap<LineageNode, u8>,
    /// Parents not held here: named in `unresolved`, never listed or walked past.
    refused: HashSet<LineageNode>,
    ancestors: Vec<(LineageNode, u8)>,
    edges: BTreeSet<EdgeRow>,
    unresolved: BTreeMap<LineageNode, UnresolvedReason>,
    truncated: bool,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct EdgeRow {
    child: LineageNode,
    parent: LineageNode,
    relation: Relation,
    basis: EdgeBasis,
    recorded_at_ms: Option<i64>,
}

/// Where a parent reached by an edge stands.
enum Place {
    /// The root or a listed ancestor: the edge joins the trace.
    Known,
    /// Not held, or past a cap.
    Skipped,
    /// Not seen yet and within the caps.
    New,
}

impl Walk {
    fn new(root: LineageNode) -> Self {
        Walk {
            listed: HashMap::from([(root.clone(), 0)]),
            root,
            refused: HashSet::new(),
            ancestors: Vec::new(),
            edges: BTreeSet::new(),
            unresolved: BTreeMap::new(),
            truncated: false,
        }
    }

    /// A new parent past the depth or the node cap is cut, and the trace is truncated.
    fn place(&mut self, parent: &LineageNode, depth: u8) -> Place {
        if self.listed.contains_key(parent) {
            return Place::Known;
        }
        if self.refused.contains(parent) {
            return Place::Skipped;
        }
        if depth > DEPTH_CAP || self.ancestors.len() >= NODE_CAP {
            self.truncated = true;
            return Place::Skipped;
        }
        Place::New
    }

    fn list(&mut self, node: LineageNode, depth: u8) {
        self.listed.insert(node.clone(), depth);
        self.ancestors.push((node, depth));
    }

    fn refuse(&mut self, node: LineageNode, reason: UnresolvedReason) {
        self.refused.insert(node.clone());
        self.unresolved.insert(node, reason);
    }

    fn into_trace(
        mut self,
        held: Option<bool>,
        children: Vec<Child>,
        children_truncated: bool,
    ) -> LineageTrace {
        self.ancestors
            .sort_by_cached_key(|(node, depth)| (*depth, node.key()));
        let mut edges: Vec<EdgeRow> = self.edges.into_iter().collect();
        edges.sort_by_cached_key(|edge| (edge.child.key(), edge.parent.key(), edge.relation));
        let mut unresolved: Vec<_> = self.unresolved.into_iter().collect();
        unresolved.sort_by_cached_key(|(node, _)| node.key());
        LineageTrace {
            node: TraceNode::from(&self.root),
            held,
            ancestors: self
                .ancestors
                .iter()
                .map(|(node, depth)| Ancestor {
                    node: node.into(),
                    depth: *depth,
                })
                .collect(),
            truncated: self.truncated,
            edges: edges
                .iter()
                .map(|edge| TraceEdge {
                    child: (&edge.child).into(),
                    parent: (&edge.parent).into(),
                    relation: edge.relation.into(),
                    basis: edge.basis,
                    recorded_at_ms: edge.recorded_at_ms,
                })
                .collect(),
            children,
            children_truncated,
            unresolved: unresolved
                .iter()
                .map(|(node, reason)| Unresolved {
                    node: node.into(),
                    reason: *reason,
                })
                .collect(),
        }
    }
}

/// A listed held sortie whose flown plan is resolved after the read that listed it.
struct Pending {
    sortie: Sortie,
    depth: u8,
    plan: PlanOf,
}

/// Where a held sortie's flown plan comes from.
pub(crate) enum PlanOf {
    /// A sortie of this GCS's own vehicles: the port knows the plan uploaded to it.
    Own(SortieIndexRow),
    /// An imported sortie: the plan its archive carried. Only an archive this GCS signed names a
    /// plan held here.
    Archived {
        own_signer: bool,
        plan: FlownPlanAnswer,
    },
}

enum Derived {
    Parent(MissionRevision, EdgeBasis),
    Nothing,
    Unresolved(UnresolvedReason),
}

/// The plan a held sortie flew, as its card shows it.
pub(crate) struct HeldPlan {
    pub(crate) plan: FlownPlanAnswer,
    /// Whether its library revision is one this GCS holds: true for its own sorties and for
    /// archives it signed.
    pub(crate) in_library: bool,
    /// The upload record it was sent in. Only an own sortie has one here.
    pub(crate) upload_id: Option<i64>,
}

pub(crate) async fn flown_plan(context: &dyn ContextPort, plan: PlanOf) -> HeldPlan {
    match plan {
        PlanOf::Own(row) => {
            let FlownUpload { plan, upload_id } = own_flown_upload(context, &row).await;
            HeldPlan {
                plan,
                in_library: true,
                upload_id,
            }
        }
        PlanOf::Archived { own_signer, plan } => HeldPlan {
            plan,
            in_library: own_signer,
            upload_id: None,
        },
    }
}

async fn derive(context: &dyn ContextPort, plan: PlanOf) -> Derived {
    match plan {
        PlanOf::Own(row) => {
            from_answer(own_flown_plan(context, &row).await, EdgeBasis::UploadRecord)
        }
        PlanOf::Archived {
            own_signer: true,
            plan,
        } => from_answer(plan, EdgeBasis::Archive),
        PlanOf::Archived {
            own_signer: false,
            plan,
        } => match from_answer(plan, EdgeBasis::Archive) {
            Derived::Parent(..) => Derived::Unresolved(UnresolvedReason::PlanNotHeld),
            other => other,
        },
    }
}

fn from_answer(answer: FlownPlanAnswer, basis: EdgeBasis) -> Derived {
    match answer {
        FlownPlanAnswer::Flown(FlownPlan {
            source: Some(source),
            ..
        }) => NonZeroU32::new(source.revision)
            .and_then(|revision| MissionRevision::new(&source.library_key, revision))
            .map_or(
                Derived::Unresolved(UnresolvedReason::PlanSourceUnknown),
                |revision| Derived::Parent(revision, basis),
            ),
        FlownPlanAnswer::Flown(_) => Derived::Unresolved(UnresolvedReason::PlanSourceUnknown),
        FlownPlanAnswer::NoPlan => Derived::Nothing,
        FlownPlanAnswer::Unavailable => Derived::Unresolved(UnresolvedReason::FlownPlanUnavailable),
    }
}

/// One read snapshot: the recorded ancestors of `frontier`, and for each new sortie parent its
/// held check and plan source. Returns the held sorties it listed.
fn read_pass(
    conn: &Connection,
    walk: &mut Walk,
    frontier: Vec<(LineageNode, u8)>,
) -> Result<Vec<Pending>, Unreadable> {
    let roots = frontier
        .iter()
        .map(|(node, depth)| Ok((node_key(node)?, *depth)))
        .collect::<Result<Vec<_>, Unreadable>>()?;
    let mut by_child: HashMap<LineageNode, Vec<Recorded>> = HashMap::new();
    for row in stored::ancestors(conn, &roots, DEPTH_CAP)? {
        let edge = recorded(&row)?;
        by_child
            .entry(LineageNode::MissionRevision(edge.revision.clone()))
            .or_default()
            .push(edge);
    }
    let mut queue = VecDeque::from(frontier);
    let mut pending = Vec::new();
    while let Some((child, depth)) = queue.pop_front() {
        for edge in by_child.remove(&child).unwrap_or_default() {
            let parent = LineageNode::Sortie(edge.sortie.clone());
            let row = EdgeRow {
                child: child.clone(),
                parent: parent.clone(),
                relation: Relation::Reinspects,
                basis: EdgeBasis::Recorded,
                recorded_at_ms: Some(edge.at),
            };
            match walk.place(&parent, depth + 1) {
                Place::Known => {
                    walk.edges.insert(row);
                }
                Place::Skipped => {}
                Place::New => match held_sortie(conn, &edge.sortie)? {
                    Some(plan) => {
                        walk.list(parent.clone(), depth + 1);
                        walk.edges.insert(row);
                        queue.push_back((parent, depth + 1));
                        pending.push(Pending {
                            sortie: edge.sortie,
                            depth: depth + 1,
                            plan,
                        });
                    }
                    None => walk.refuse(parent, UnresolvedReason::SortieNotHeld),
                },
            }
        }
    }
    Ok(pending)
}

/// The recorded children of `node`, newest first, and whether more were recorded.
fn children_of(conn: &Connection, node: &LineageNode) -> Result<(Vec<Child>, bool), Unreadable> {
    let rows = stored::children(conn, &node_key(node)?, CHILDREN_CAP + 1)?;
    let truncated = rows.len() > CHILDREN_CAP;
    let children = rows
        .iter()
        .take(CHILDREN_CAP)
        .map(|row| {
            let edge = recorded(row)?;
            Ok(Child {
                node: (&LineageNode::MissionRevision(edge.revision)).into(),
                relation: TraceRelation::Reinspects,
                recorded_at_ms: edge.at,
            })
        })
        .collect::<Result<_, Unreadable>>()?;
    Ok((children, truncated))
}

/// A stored edge in the vocabulary: a mission revision reinspects a sortie.
struct Recorded {
    revision: MissionRevision,
    sortie: Sortie,
    at: i64,
}

/// A row outside the vocabulary is unreadable, never skipped: skipping it would show a parent as
/// absent.
fn recorded(row: &StoredEdge) -> Result<Recorded, Unreadable> {
    match (
        Relation::parse(&row.relation),
        stored_node(&row.child),
        stored_node(&row.parent),
    ) {
        (
            Some(Relation::Reinspects),
            Some(LineageNode::MissionRevision(revision)),
            Some(LineageNode::Sortie(sortie)),
        ) => Ok(Recorded {
            revision,
            sortie,
            at: row.recorded_at_ms,
        }),
        _ => {
            tracing::error!(
                child = row.child,
                parent = row.parent,
                relation = row.relation,
                "a lineage row is outside the vocabulary"
            );
            Err(Unreadable)
        }
    }
}

/// The node a stored key names, only when the key is its one spelling.
fn stored_node(key: &str) -> Option<LineageNode> {
    let (kind, id) = key.split_once(':')?;
    LineageNode::parse(kind, id).filter(|node| node.key() == key)
}

fn node_key(node: &LineageNode) -> Result<NodeKey, Unreadable> {
    NodeKey::parse(&node.key()).ok_or(Unreadable)
}

/// `Some` with its plan source when the archive holds `sortie`. An imported sortie keeps the
/// archive's context at the generation held; any other held sortie is this GCS's own.
fn held_sortie(conn: &Connection, sortie: &Sortie) -> Result<Option<PlanOf>, Unreadable> {
    let key = DeviceId::parse(sortie.device_id())
        .zip(SortieId::parse(sortie.sortie_id()))
        .map(|(device, sortie)| SortieKey { device, sortie })
        .ok_or(Unreadable)?;
    plan_of(conn, &key)
}

/// Where the flown plan of `key` comes from, when the archive holds it.
pub(crate) fn plan_of(conn: &Connection, key: &SortieKey) -> Result<Option<PlanOf>, Unreadable> {
    let Some(held) = index::get(conn, key)? else {
        return Ok(None);
    };
    let archived = conn
        .query_row(
            "SELECT trust, json_extract(sortie_json, '$.context.flown_plan'), flown_plan
             FROM sortie_context WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3",
            params![
                key.device.as_str(),
                key.sortie.as_str(),
                index::generation_column(held.row.generation)?
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((trust, part, plan)) = archived else {
        return Ok(Some(PlanOf::Own(held.row)));
    };
    let unreadable = || {
        tracing::error!(%key.device, %key.sortie, "a sortie's archived flown plan is unreadable");
        Unreadable
    };
    let own_signer = match trust.as_str() {
        "own" => true,
        "accepted" => false,
        _ => return Err(unreadable()),
    };
    let part: ContextPart = part
        .and_then(|text| serde_json::from_str(&text).ok())
        .ok_or_else(unreadable)?;
    let plan = match (part.status, plan) {
        (ContextStatus::Included, Some(text)) => {
            FlownPlanAnswer::Flown(serde_json::from_str(&text).map_err(|_| unreadable())?)
        }
        (ContextStatus::Included, None) => return Err(unreadable()),
        (ContextStatus::Absent, _) => FlownPlanAnswer::NoPlan,
        (ContextStatus::Unavailable, _) => FlownPlanAnswer::Unavailable,
    };
    Ok(Some(PlanOf::Archived { own_signer, plan }))
}
