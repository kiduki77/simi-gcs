//! Mission templates (spec MIS-45): a run of ordinary commands saved with a reference point, and
//! inserted into a plan at another point. Inserting moves every position by its local north and
//! east offset from the reference point, gives the steps fresh ids, and rewrites jump targets to
//! them. The inserted steps are ordinary plan steps; the plan check is the only gate to upload.

pub mod http;

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_geo::drone::{Geodetic, LocalNed};
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::{self, OptionalExtension, Transaction, params};
use simi_store::{Durability, Store, StoreError};
use utoipa::ToSchema;

use crate::library::{check_name, now_ms, updated_by};
use crate::plan::{AltitudeFrame, MissionItem, PlanAltitude, PlanPoint, PlanStep};

/// Every non-intent step is at least one mission item, so a longer template never fits.
pub const MAX_TEMPLATE_STEPS: usize = 750;

/// The farthest a template's point may be from its anchor, horizontally.
pub const MAX_TEMPLATE_RADIUS_M: f64 = 10_000.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MissionTemplate {
    pub steps: Vec<PlanStep>,
    /// The reference point the steps' positions are offsets from.
    pub anchor: PlanPoint,
}

/// A template's key: 32 lowercase hex digits, made by the server.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, ToSchema)]
#[schema(value_type = String, pattern = "^[0-9a-f]{32}$")]
pub struct TemplateKey(String);

impl TemplateKey {
    fn fresh() -> TemplateKey {
        TemplateKey(random_hex::<16>())
    }

    pub fn parse(text: &str) -> Option<TemplateKey> {
        (text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .then(|| TemplateKey(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct StoredMissionTemplate {
    pub key: TemplateKey,
    pub name: String,
    pub revision: u32,
    pub updated_by: String,
    /// Unix milliseconds.
    pub updated_at: i64,
    pub template: MissionTemplate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateProblemCode {
    Empty,
    TooManySteps,
    DuplicateStepId,
    IntentStep,
    AmslAltitude,
    NeedsPosition,
    InvalidPosition,
    JumpOutside,
    TooFar,
    InvalidAnchor,
}

/// One thing wrong with a template. `step_index` is `null` for the template as a whole.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TemplateProblem {
    pub code: TemplateProblemCode,
    pub step_index: Option<usize>,
    pub params: serde_json::Map<String, serde_json::Value>,
}

/// An anchor outside WGS84 range, or not finite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidAnchor;

#[derive(Debug, Clone, PartialEq)]
pub enum TemplateError {
    UnknownTemplate,
    /// Another write changed the template since `base_revision`. Nothing changed.
    RevisionConflict {
        current: u32,
    },
    InvalidTemplate(Vec<TemplateProblem>),
    InvalidName,
    InvalidAnchor,
    Storage,
}

impl From<StoreError> for TemplateError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "mission template store failed");
        TemplateError::Storage
    }
}

impl From<rusqlite::Error> for TemplateError {
    fn from(error: rusqlite::Error) -> Self {
        StoreError::from(error).into()
    }
}

/// Every problem of a template, or nothing.
pub fn check(template: &MissionTemplate) -> Result<(), Vec<TemplateProblem>> {
    use TemplateProblemCode as Code;
    let mut problems = Vec::new();
    let steps = &template.steps;
    if steps.is_empty() {
        problems.push(problem(Code::Empty, None, []));
    }
    if steps.len() > MAX_TEMPLATE_STEPS {
        problems.push(problem(
            Code::TooManySteps,
            None,
            [
                ("count", steps.len().into()),
                ("max", MAX_TEMPLATE_STEPS.into()),
            ],
        ));
    }
    let frame = ground(template.anchor).map(LocalNed::new);
    if frame.is_none() {
        problems.push(problem(Code::InvalidAnchor, None, []));
    }
    let ids: HashSet<&str> = steps.iter().map(|step| step.id.as_str()).collect();
    let mut seen = HashSet::new();
    for (index, step) in steps.iter().enumerate() {
        let at_step = |code, params| problem(code, Some(index), params);
        if !seen.insert(step.id.as_str()) {
            problems.push(at_step(
                Code::DuplicateStepId,
                vec![("id", step.id.clone().into())],
            ));
        }
        match &step.item {
            MissionItem::Intent { .. } => {
                problems.push(at_step(Code::IntentStep, vec![]));
                continue;
            }
            MissionItem::Jump { target, .. } if !ids.contains(target.as_str()) => {
                problems.push(at_step(
                    Code::JumpOutside,
                    vec![("target", target.clone().into())],
                ));
            }
            _ => {}
        }
        if altitude(&step.item).is_some_and(|alt| alt.frame == AltitudeFrame::Amsl) {
            problems.push(at_step(Code::AmslAltitude, vec![]));
        }
        match position(&step.item) {
            None => {}
            Some(None) => problems.push(at_step(Code::NeedsPosition, vec![])),
            Some(Some(point)) => match (ground(point), &frame) {
                (None, _) => problems.push(at_step(Code::InvalidPosition, vec![])),
                (Some(point), Some(frame)) => {
                    let distance = horizontal_m(frame, point);
                    if distance > MAX_TEMPLATE_RADIUS_M {
                        problems.push(at_step(
                            Code::TooFar,
                            vec![
                                ("distance_m", distance.into()),
                                ("max_m", MAX_TEMPLATE_RADIUS_M.into()),
                            ],
                        ));
                    }
                }
                (Some(_), None) => {}
            },
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// The template's steps moved to `anchor`, with fresh ids.
///
/// Each position keeps its north, east and down offset from the template's anchor, measured in
/// the anchor's local frame at ellipsoid height 0 and laid out again from `anchor`; the height of
/// the result is dropped, as plan points have none. Ids are `tpl-<random>-<index>`, new on every
/// call, and jumps name the new id of their target. `template` is one [`check`] passed: a point
/// it would refuse stays as it is, for the plan check to refuse.
pub fn instantiate(
    template: &MissionTemplate,
    anchor: PlanPoint,
) -> Result<Vec<PlanStep>, InvalidAnchor> {
    let from = LocalNed::new(ground(template.anchor).ok_or(InvalidAnchor)?);
    let to = LocalNed::new(ground(anchor).ok_or(InvalidAnchor)?);
    let call = random_hex::<8>();
    let new_id = |index: usize| format!("tpl-{call}-{index}");
    let ids: HashMap<&str, String> = template
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| (step.id.as_str(), new_id(index)))
        .collect();
    let moved = |point: PlanPoint| -> PlanPoint {
        ground(point)
            .and_then(|point| to.to_geodetic(from.to_ned(point)).ok())
            .map_or(point, |at| PlanPoint {
                lat_deg: at.lat_deg(),
                lon_deg: at.lon_deg(),
            })
    };
    Ok(template
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let mut item = step.item.clone();
            if let MissionItem::Jump { target, .. } = &mut item
                && let Some(id) = ids.get(target.as_str())
            {
                target.clone_from(id);
            }
            if let Some(Some(point)) = position_mut(&mut item) {
                *point = moved(*point);
            }
            PlanStep {
                id: new_id(index),
                item,
            }
        })
        .collect())
}

fn problem(
    code: TemplateProblemCode,
    step_index: Option<usize>,
    params: impl IntoIterator<Item = (&'static str, serde_json::Value)>,
) -> TemplateProblem {
    TemplateProblem {
        code,
        step_index,
        params: params
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    }
}

fn ground(point: PlanPoint) -> Option<Geodetic> {
    Geodetic::new(point.lat_deg, point.lon_deg, 0.0).ok()
}

/// The horizontal norm of `point` in `frame`, both at ellipsoid height 0.
fn horizontal_m(frame: &LocalNed, point: Geodetic) -> f64 {
    let [north, east, _] = frame.to_ned(point);
    north.hypot(east)
}

/// `None` for an item with no position; `Some(None)` for one still without it.
fn position(item: &MissionItem) -> Option<Option<PlanPoint>> {
    match item {
        MissionItem::Waypoint { at, .. }
        | MissionItem::LoiterTime { at, .. }
        | MissionItem::LoiterTurns { at, .. }
        | MissionItem::LoiterUnlimited { at, .. }
        | MissionItem::LoiterToAlt { at, .. }
        | MissionItem::SetRoi { at, .. } => Some(*at),
        MissionItem::Takeoff { .. }
        | MissionItem::Land
        | MissionItem::Rtl
        | MissionItem::Delay { .. }
        | MissionItem::ChangeSpeed { .. }
        | MissionItem::ConditionYaw { .. }
        | MissionItem::ClearRoi
        | MissionItem::Jump { .. }
        | MissionItem::Gimbal { .. }
        | MissionItem::Intent { .. } => None,
    }
}

fn position_mut(item: &mut MissionItem) -> Option<&mut Option<PlanPoint>> {
    match item {
        MissionItem::Waypoint { at, .. }
        | MissionItem::LoiterTime { at, .. }
        | MissionItem::LoiterTurns { at, .. }
        | MissionItem::LoiterUnlimited { at, .. }
        | MissionItem::LoiterToAlt { at, .. }
        | MissionItem::SetRoi { at, .. } => Some(at),
        _ => None,
    }
}

fn altitude(item: &MissionItem) -> Option<&PlanAltitude> {
    match item {
        MissionItem::Takeoff { alt }
        | MissionItem::Waypoint { alt, .. }
        | MissionItem::LoiterTime { alt, .. }
        | MissionItem::LoiterTurns { alt, .. }
        | MissionItem::LoiterUnlimited { alt, .. }
        | MissionItem::LoiterToAlt { alt, .. }
        | MissionItem::SetRoi { alt, .. } => Some(alt),
        MissionItem::Land
        | MissionItem::Rtl
        | MissionItem::Delay { .. }
        | MissionItem::ChangeSpeed { .. }
        | MissionItem::ConditionYaw { .. }
        | MissionItem::ClearRoi
        | MissionItem::Jump { .. }
        | MissionItem::Gimbal { .. }
        | MissionItem::Intent { .. } => None,
    }
}

fn random_hex<const N: usize>() -> String {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("the OS random source works");
    hex::encode(bytes)
}

const CREATE: EventKind = EventKind::setting("ops.mission_template.create");
const UPDATE: EventKind = EventKind::setting("ops.mission_template.update");
const DELETE: EventKind = EventKind::setting("ops.mission_template.delete");

const COLUMNS: &str = "key, name, steps_json, anchor, revision, updated_by, updated_at";

#[derive(Clone)]
pub struct Templates {
    store: Store,
}

impl Templates {
    pub fn new(store: Store) -> Templates {
        Templates { store }
    }

    /// Every template, by name then key. One row that no longer parses makes the whole list
    /// unavailable, as the list carries every template's steps.
    pub async fn list(&self) -> Result<Vec<StoredMissionTemplate>, TemplateError> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare(&format!(
                    "SELECT {COLUMNS} FROM mission_templates ORDER BY name, key"
                ))?;
                let rows = statement.query_map([], StoredRow::of)?;
                rows.map(|row| row?.parse()).collect()
            })
            .await
    }

    pub async fn create(
        &self,
        name: String,
        template: MissionTemplate,
        actor: Actor,
    ) -> Result<StoredMissionTemplate, TemplateError> {
        let saved = saved(name, template, &actor)?;
        let key = TemplateKey::fresh();
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    &format!("INSERT INTO mission_templates ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)"),
                    params![key.as_str(), saved.name, saved.steps_json, saved.anchor, saved.by, saved.at],
                )?;
                let audited = json!({ "key": key.as_str(), "name": saved.name, "revision": 1 });
                record_audit(tx, &actor, CREATE, &target(&key), &audited)?;
                Ok(saved.stored(key, 1))
            })
            .await
    }

    /// Saves the next revision, if `base_revision` is still the current one. Reads none of the
    /// stored steps, so it also replaces a template that no longer parses.
    pub async fn update(
        &self,
        key: TemplateKey,
        base_revision: u32,
        name: String,
        template: MissionTemplate,
        actor: Actor,
    ) -> Result<StoredMissionTemplate, TemplateError> {
        let saved = saved(name, template, &actor)?;
        self.store
            .write(Durability::Normal, move |tx| {
                let changed = tx.execute(
                    "UPDATE mission_templates SET name = ?3, steps_json = ?4, anchor = ?5, \
                     revision = revision + 1, updated_by = ?6, updated_at = ?7 \
                     WHERE key = ?1 AND revision = ?2",
                    params![
                        key.as_str(),
                        base_revision,
                        saved.name,
                        saved.steps_json,
                        saved.anchor,
                        saved.by,
                        saved.at
                    ],
                )?;
                if changed == 0 {
                    return Err(match current(tx, &key)? {
                        None => TemplateError::UnknownTemplate,
                        Some((_, current)) => TemplateError::RevisionConflict { current },
                    });
                }
                let revision = base_revision + 1;
                let audited = json!({
                    "key": key.as_str(), "name": saved.name,
                    "base_revision": base_revision, "revision": revision,
                });
                record_audit(tx, &actor, UPDATE, &target(&key), &audited)?;
                Ok(saved.stored(key, revision))
            })
            .await
    }

    /// Removes the template. Reads none of the stored steps, so it also removes one that no
    /// longer parses.
    pub async fn delete(&self, key: TemplateKey, actor: Actor) -> Result<(), TemplateError> {
        self.store
            .write(Durability::Normal, move |tx| {
                let (name, revision) = current(tx, &key)?.ok_or(TemplateError::UnknownTemplate)?;
                tx.execute(
                    "DELETE FROM mission_templates WHERE key = ?1",
                    params![key.as_str()],
                )?;
                let audited = json!({ "key": key.as_str(), "name": name, "revision": revision });
                record_audit(tx, &actor, DELETE, &target(&key), &audited)?;
                Ok(())
            })
            .await
    }

    /// The current revision's steps moved to `anchor`.
    pub async fn instantiate(
        &self,
        key: TemplateKey,
        anchor: PlanPoint,
    ) -> Result<Vec<PlanStep>, TemplateError> {
        let stored = self
            .store
            .read(move |conn| {
                conn.query_row(
                    &format!("SELECT {COLUMNS} FROM mission_templates WHERE key = ?1"),
                    params![key.as_str()],
                    StoredRow::of,
                )
                .optional()?
                .ok_or(TemplateError::UnknownTemplate)?
                .parse()
            })
            .await?;
        instantiate(&stored.template, anchor).map_err(|InvalidAnchor| TemplateError::InvalidAnchor)
    }
}

/// A checked template ready to write.
struct Saved {
    name: String,
    template: MissionTemplate,
    steps_json: String,
    anchor: String,
    by: String,
    at: i64,
}

fn saved(name: String, template: MissionTemplate, actor: &Actor) -> Result<Saved, TemplateError> {
    check_name(&name).ok_or(TemplateError::InvalidName)?;
    check(&template).map_err(TemplateError::InvalidTemplate)?;
    Ok(Saved {
        steps_json: serde_json::to_string(&template.steps).expect("plan steps serialize"),
        anchor: serde_json::to_string(&template.anchor).expect("a plan point serializes"),
        name,
        template,
        by: updated_by(actor),
        at: now_ms(),
    })
}

impl Saved {
    fn stored(self, key: TemplateKey, revision: u32) -> StoredMissionTemplate {
        StoredMissionTemplate {
            key,
            name: self.name,
            revision,
            updated_by: self.by,
            updated_at: self.at,
            template: self.template,
        }
    }
}

/// The columns of [`COLUMNS`], in that order, before the JSON ones are parsed.
struct StoredRow {
    key: String,
    name: String,
    steps_json: String,
    anchor: String,
    revision: u32,
    updated_by: String,
    updated_at: i64,
}

impl StoredRow {
    fn of(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRow> {
        Ok(StoredRow {
            key: row.get(0)?,
            name: row.get(1)?,
            steps_json: row.get(2)?,
            anchor: row.get(3)?,
            revision: row.get(4)?,
            updated_by: row.get(5)?,
            updated_at: row.get(6)?,
        })
    }

    fn parse(self) -> Result<StoredMissionTemplate, TemplateError> {
        let unreadable = |error: serde_json::Error| {
            tracing::error!(%error, key = %self.key, "a stored mission template does not parse");
            TemplateError::Storage
        };
        let steps = serde_json::from_str(&self.steps_json).map_err(unreadable)?;
        let anchor = serde_json::from_str(&self.anchor).map_err(unreadable)?;
        Ok(StoredMissionTemplate {
            key: TemplateKey(self.key),
            name: self.name,
            revision: self.revision,
            updated_by: self.updated_by,
            updated_at: self.updated_at,
            template: MissionTemplate { steps, anchor },
        })
    }
}

/// The name and revision of the template `key`, if it exists.
fn current(tx: &Transaction<'_>, key: &TemplateKey) -> rusqlite::Result<Option<(String, u32)>> {
    tx.query_row(
        "SELECT name, revision FROM mission_templates WHERE key = ?1",
        params![key.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

fn target(key: &TemplateKey) -> String {
    format!("/api/ops/v1/mission-templates/{}", key.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waypoint(id: &str, at: PlanPoint) -> PlanStep {
        PlanStep {
            id: id.to_owned(),
            item: MissionItem::Waypoint {
                at: Some(at),
                alt: PlanAltitude {
                    m: 30.0,
                    frame: AltitudeFrame::Relative,
                },
                hold_s: 0.0,
                accept_radius_m: 0.0,
            },
        }
    }

    fn point(lat_deg: f64, lon_deg: f64) -> PlanPoint {
        PlanPoint { lat_deg, lon_deg }
    }

    fn at(step: &PlanStep) -> PlanPoint {
        position(&step.item).flatten().unwrap()
    }

    fn offset(anchor: PlanPoint, north: f64, east: f64) -> PlanPoint {
        let at = LocalNed::new(ground(anchor).unwrap())
            .to_geodetic([north, east, 0.0])
            .unwrap();
        point(at.lat_deg(), at.lon_deg())
    }

    #[test]
    fn the_same_anchor_keeps_every_position() {
        let anchor = point(36.35, 127.38);
        let steps = vec![
            waypoint("a", offset(anchor, 120.0, -40.0)),
            waypoint("b", offset(anchor, -900.0, 2500.0)),
        ];
        let template = MissionTemplate { steps, anchor };
        assert_eq!(check(&template), Ok(()));
        let out = instantiate(&template, anchor).unwrap();
        for (was, now) in template.steps.iter().zip(&out) {
            let (was, now) = (at(was), at(now));
            assert!((was.lat_deg - now.lat_deg).abs() < 1e-9, "{was:?} {now:?}");
            assert!((was.lon_deg - now.lon_deg).abs() < 1e-9, "{was:?} {now:?}");
        }
    }

    #[test]
    fn a_template_moves_across_the_antimeridian() {
        let anchor = point(-16.5, 179.995);
        let east = offset(anchor, 0.0, 1500.0);
        assert!(
            east.lon_deg < -179.0,
            "the point is past the antimeridian: {east:?}"
        );
        let template = MissionTemplate {
            steps: vec![waypoint("w", east)],
            anchor,
        };
        assert_eq!(check(&template), Ok(()));

        let site = point(36.35, 127.38);
        let out = instantiate(&template, site).unwrap();
        let [north, east, _] =
            LocalNed::new(ground(site).unwrap()).to_ned(ground(at(&out[0])).unwrap());
        assert!(
            north.abs() < 1e-3 && (east - 1500.0).abs() < 1e-3,
            "{north} {east}"
        );

        let back = instantiate(&template, point(-16.5, -179.999)).unwrap();
        assert!(at(&back[0]).lon_deg > -180.0 && at(&back[0]).lon_deg < -179.9);
    }

    async fn store(dir: &std::path::Path) -> Store {
        let store = Store::open(&dir.join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, crate::MIGRATIONS])
            .await
            .unwrap();
        store
    }

    fn operator() -> Actor {
        Actor::User {
            id: 1,
            username: "kim".to_owned(),
            role: simi_http::Role::Operator,
        }
    }

    fn simple() -> MissionTemplate {
        let anchor = point(36.35, 127.38);
        MissionTemplate {
            steps: vec![waypoint("w", offset(anchor, 0.0, 100.0))],
            anchor,
        }
    }

    #[tokio::test]
    async fn names_follow_the_library_rules() {
        let dir = tempfile::tempdir().unwrap();
        let templates = Templates::new(store(dir.path()).await);
        for name in ["", "   ", "a\nb", &"x".repeat(101)] {
            let refused = templates
                .create(name.to_owned(), simple(), operator())
                .await;
            assert_eq!(refused, Err(TemplateError::InvalidName), "{name:?}");
        }
        let longest = "가".repeat(100);
        let saved = templates
            .create(longest.clone(), simple(), operator())
            .await
            .unwrap();
        assert_eq!(saved.name, longest);
        let refused = templates
            .update(saved.key, 1, String::new(), simple(), operator())
            .await;
        assert_eq!(refused, Err(TemplateError::InvalidName));
    }

    #[tokio::test]
    async fn the_list_is_by_name_then_key_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let first = store(dir.path()).await;
        let templates = Templates::new(first.clone());
        for name in ["b", "a", "a"] {
            templates
                .create(name.to_owned(), simple(), operator())
                .await
                .unwrap();
        }
        let listed = templates.list().await.unwrap();
        let names: Vec<&str> = listed.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "a", "b"]);
        assert!(listed[0].key < listed[1].key);
        assert_eq!(listed[0].updated_by, "kim");
        drop(templates);
        first.close().await.unwrap();

        let reopened = Templates::new(store(dir.path()).await);
        assert_eq!(reopened.list().await.unwrap(), listed);
    }
}
