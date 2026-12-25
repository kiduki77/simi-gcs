//! The GCS settings document. It is split into the sections of the settings window, and each
//! section has one owner crate and one document type. A section is saved whole, under a version
//! that rises by one on every change, and every change is audited in its own transaction.
//!
//! The documents live in the `settings` table of `gcs.db`. `var/gcs-config.json` is not a
//! settings document: it holds what the process needs before the store opens (listen address,
//! ports, `Host` names), is edited by hand or by the first-run network step, and is read once at
//! start.
//!
//! No document holds a secret. A secret, such as a map key, lives in `var/gcs-secrets.json` with
//! the route of the section that owns it, and that route answers only whether it is set. So a
//! settings document, its preview, and its audit rows are safe to show to anyone who may read it.
//!
//! A section with no fields yet holds [`NoSettingsYet`]. Its owner replaces that with its own
//! document type in the [`sections!`] table.

use std::net::IpAddr;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, EventKind, Params, Role, RouteSpec,
    Routes, record_audit,
};
use simi_store::rusqlite::{self, Connection, OptionalExtension};
use simi_store::{Durability, MigrationSet, Store, StoreError};
use utoipa::{IntoParams, ToSchema};

use crate::assembly::PLATFORM_API;

/// The `settings` table.
pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("platform_settings", ["0001_settings"]);

const PUT: EventKind = EventKind::setting("platform.settings.put");

/// A section's document type: how a document an admin sent becomes the one that is saved.
pub trait SettingsDoc: Serialize + DeserializeOwned + Default {
    /// The document normalized as it will be saved, or every field that is not valid.
    fn validate(self) -> Result<Self, Vec<SettingsFieldError>>;
}

/// The crate that owns a section's document and the plan units that put things in it. Nothing
/// reads it at run time; `every_section_has_owner` holds it to the plan.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    pub krate: &'static str,
    pub units: &'static [&'static str],
}

/// One row per section: its id, document type, and owner. The order is the settings window's.
macro_rules! sections {
    ($(
        $(#[doc = $doc:literal])*
        $variant:ident($settings:ty) owned_by $krate:literal for [$($unit:literal),+ $(,)?];
    )+) => {
        /// A section of the settings window. The id is kebab case (`rtk-site`).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
        #[serde(rename_all = "kebab-case")]
        pub enum SettingsSection {
            $($(#[doc = $doc])* $variant,)+
        }

        #[cfg(test)]
        impl SettingsSection {
            pub const ALL: &[SettingsSection] = &[$(SettingsSection::$variant),+];

            pub const fn owner(self) -> Owner {
                match self {
                    $(SettingsSection::$variant => Owner { krate: $krate, units: &[$($unit),+] },)+
                }
            }
        }

        /// One section's document, tagged with its section.
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
        #[serde(tag = "section", content = "doc", rename_all = "kebab-case")]
        pub enum SectionSettings {
            $($variant($settings),)+
        }

        impl SectionSettings {
            pub fn section(&self) -> SettingsSection {
                match self {
                    $(SectionSettings::$variant(_) => SettingsSection::$variant,)+
                }
            }

            fn defaults(section: SettingsSection) -> SectionSettings {
                match section {
                    $(SettingsSection::$variant => SectionSettings::$variant(<$settings>::default()),)+
                }
            }

            /// `doc` as `section`'s document type, validated and normalized.
            fn parse(section: SettingsSection, doc: Value) -> Result<SectionSettings, Vec<SettingsFieldError>> {
                match section {
                    $(SettingsSection::$variant => parse_doc::<$settings>(doc).map(SectionSettings::$variant),)+
                }
            }

            fn doc(&self) -> Value {
                let doc = match self {
                    $(SectionSettings::$variant(doc) => serde_json::to_value(doc),)+
                };
                doc.expect("a settings document serializes")
            }
        }
    };
}

sections! {
    /// GCS name, identity, language, theme, start location.
    General(GeneralSettings) owned_by "simi-gcs" for ["G3-04", "G3-03"];
    /// Network adapters, MAVLink links, stream rates.
    Network(NoSettingsYet) owned_by "ops-link" for ["G2-09", "G3-05"];
    /// VWorld key, terrain, map downloads, world packages, kept V-World layers, the field
    /// analysis of world captures.
    Map(MapSettings) owned_by "simi-gcs" for ["G3-05", "G4-05", "G4-06", "G4-07", "G4-20", "G4-36", "G6-20"];
    /// The video server and its test.
    Video(VideoSettings) owned_by "ops-video" for ["G3-06", "G6-13"];
    /// Toast and inbox preferences by notice kind.
    Notifications(NoSettingsYet) owned_by "simi-gcs" for ["G3-08"];
    /// Site profiles, RTK profiles, site-wide signing.
    RtkSite(NoSettingsYet) owned_by "fleet-config" for ["G5-11", "G5-13"];
    /// Payload models and units.
    Payload(NoSettingsYet) owned_by "catalog" for ["G5-01", "G5-08"];
    /// Users, service tokens, signing keys, install token location.
    Security(NoSettingsYet) owned_by "accounts" for ["G3-01", "G5-19", "G5-23", "G5-29"];
    /// AI assistant providers and per-task models.
    Assistant(NoSettingsYet) owned_by "assistant" for ["G7-01", "G7-07"];
    /// Backups, exports, restore, retention.
    Backup(BackupSettings) owned_by "simi-gcs" for ["G8-01", "G8-02", "G8-03", "G6-10"];
    /// The audit log.
    Audit(NoSettingsYet) owned_by "simi-gcs" for ["G3-07"];
    /// System check, GCS health, metrics.
    Diagnostics(NoSettingsYet) owned_by "simi-gcs" for ["G3-05", "G3-07"];
}

impl SettingsSection {
    fn id(self) -> String {
        match serde_json::to_value(self) {
            Ok(Value::String(id)) => id,
            _ => unreachable!("a section serializes as its id"),
        }
    }
}

/// The document of a section whose owner has not added fields yet: `{}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NoSettingsYet {}

impl SettingsDoc for NoSettingsYet {
    fn validate(self) -> Result<Self, Vec<SettingsFieldError>> {
        Ok(self)
    }
}

pub const MAX_GCS_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GeneralSettings {
    /// What operators and vehicles call this GCS. Trimmed, 1 to 64 characters.
    pub gcs_name: String,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        GeneralSettings {
            gcs_name: "Simi GCS".to_owned(),
        }
    }
}

impl SettingsDoc for GeneralSettings {
    fn validate(self) -> Result<Self, Vec<SettingsFieldError>> {
        let gcs_name = self.gcs_name.trim().to_owned();
        let error = if gcs_name.is_empty() {
            Some(SettingsFieldError::new(
                "gcs_name",
                SettingsFieldErrorCode::Required,
            ))
        } else if gcs_name.chars().count() > MAX_GCS_NAME_CHARS {
            Some(
                SettingsFieldError::new("gcs_name", SettingsFieldErrorCode::TooLong)
                    .with("max_chars", MAX_GCS_NAME_CHARS),
            )
        } else if gcs_name.chars().any(char::is_control) {
            Some(SettingsFieldError::new(
                "gcs_name",
                SettingsFieldErrorCode::InvalidCharacters,
            ))
        } else {
            None
        };
        match error {
            Some(error) => Err(vec![error]),
            None => Ok(GeneralSettings { gcs_name }),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MapSettings {
    pub terrain: TerrainSettings,
    #[serde(default)]
    pub airspace: AirspaceSettings,
    /// A document saved without it reads, and saves, as the default 150.
    #[serde(default)]
    pub altitude: AltitudeSettings,
    /// A document saved without it reads, and saves, as the defaults.
    #[serde(default)]
    pub field_analysis: FieldAnalysisSettings,
}

impl SettingsDoc for MapSettings {
    fn validate(self) -> Result<Self, Vec<SettingsFieldError>> {
        let mut errors = Vec::new();
        let mut bound = |field: &str, value: u32, range: std::ops::RangeInclusive<u32>| {
            if !range.contains(&value) {
                errors.push(
                    SettingsFieldError::new(field, SettingsFieldErrorCode::OutOfRange)
                        .with("min", *range.start())
                        .with("max", *range.end()),
                );
            }
        };
        bound(
            "airspace.max_age_days",
            self.airspace.max_age_days,
            MIN_AIRSPACE_AGE_DAYS..=MAX_AIRSPACE_AGE_DAYS,
        );
        bound(
            "altitude.default_max_agl_m",
            self.altitude.default_max_agl_m,
            MAX_AGL_M,
        );
        for out in self.field_analysis.analyser().out_of_range() {
            errors.push(
                SettingsFieldError::new(
                    &format!("field_analysis.{}", out.field),
                    SettingsFieldErrorCode::OutOfRange,
                )
                .with("min", out.min)
                .with("max", out.max),
            );
        }
        if errors.is_empty() {
            Ok(self)
        } else {
            Err(errors)
        }
    }
}

pub const MIN_AIRSPACE_AGE_DAYS: u32 = 1;
pub const MAX_AIRSPACE_AGE_DAYS: u32 = 365;

/// Plan decision 27. No code caps flight altitude: the highest limit is the highest altitude a
/// command can carry.
pub const MAX_AGL_M: std::ops::RangeInclusive<u32> = 1..=(ops_vehicle::AltM::MAX as u32);
pub const DEFAULT_MAX_AGL_M: u32 = 150;

/// Read on every altitude command's validation and by the mission altitude check (spec C-9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AltitudeSettings {
    /// Metres above the ground no mission or command flies without an approval number. Whole
    /// metres, 1 to 10000.
    #[schema(minimum = 1, maximum = 10_000)]
    pub default_max_agl_m: u32,
}

impl Default for AltitudeSettings {
    fn default() -> Self {
        AltitudeSettings {
            default_max_agl_m: DEFAULT_MAX_AGL_M,
        }
    }
}

/// Read by the field analyser at each landing and each run it starts (G6-20).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FieldAnalysisSettings {
    /// Analyse a world capture sortie when its vehicle lands.
    pub auto: bool,
    /// The time one analysis may take, seconds. 60 to 3600.
    #[schema(minimum = 60, maximum = 3600)]
    pub time_budget_s: u32,
    /// What a reshoot request this GCS files may ask of one flight.
    pub reshoot: ReshootBudgetSettings,
    /// Run the learned quality predictor on a GPU machine (G6-21). A document saved before it
    /// existed reads `false`: no gain was measured on base Pi3X (G6-21).
    #[serde(default)]
    pub predictor: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReshootBudgetSettings {
    /// At least 1.
    pub max_images: u32,
    /// Above 0.
    pub max_path_m: f64,
    /// Above 0.
    pub max_time_s: f64,
    /// Lowest and highest flight height above the ground, metres: the lowest 5 to 500, the
    /// highest from the lowest to 20000.
    pub alt_agl_m: [f64; 2],
}

impl Default for FieldAnalysisSettings {
    fn default() -> Self {
        let analyser = ops_records::field_analysis::FieldAnalysisSettings::default();
        FieldAnalysisSettings {
            auto: analyser.auto,
            time_budget_s: analyser.time_budget_s,
            reshoot: ReshootBudgetSettings {
                max_images: analyser.reshoot.max_images,
                max_path_m: analyser.reshoot.max_path_m,
                max_time_s: analyser.reshoot.max_time_s,
                alt_agl_m: [analyser.reshoot.alt_agl_m.0, analyser.reshoot.alt_agl_m.1],
            },
            predictor: false,
        }
    }
}

impl FieldAnalysisSettings {
    /// The settings as the analyser reads them.
    pub fn analyser(&self) -> ops_records::field_analysis::FieldAnalysisSettings {
        let mut analyser = ops_records::field_analysis::FieldAnalysisSettings {
            auto: self.auto,
            time_budget_s: self.time_budget_s,
            predictor: self.predictor,
            ..Default::default()
        };
        analyser.reshoot.max_images = self.reshoot.max_images;
        analyser.reshoot.max_path_m = self.reshoot.max_path_m;
        analyser.reshoot.max_time_s = self.reshoot.max_time_s;
        analyser.reshoot.alt_agl_m = (self.reshoot.alt_agl_m[0], self.reshoot.alt_agl_m[1]);
        analyser
    }
}

/// Read whenever kept V-World layers are shown or checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AirspaceSettings {
    /// A kept layer older than this many days is stale, which the airspace check never passes.
    /// 1 to 365; 28 is one aeronautical information cycle.
    pub max_age_days: u32,
}

impl Default for AirspaceSettings {
    fn default() -> Self {
        AirspaceSettings {
            max_age_days: ops_mission::vworld::DEFAULT_MAX_AGE_DAYS,
        }
    }
}

/// Read on every terrain request that needs a tile this PC does not have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TerrainSettings {
    /// Fetch a missing Copernicus GLO-30 tile from the internet, waiting at most 3 s. Off, a
    /// place with no tile on this PC has no height.
    pub online_fallback: bool,
}

impl Default for TerrainSettings {
    fn default() -> Self {
        TerrainSettings {
            online_fallback: true,
        }
    }
}

/// Read whenever the video server is set up, never copied at start, so a saved change applies
/// without a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VideoSettings {
    pub enabled: bool,
    /// The address vehicles push video to and browsers play it from. `null` is this PC's
    /// loopback, for a GCS that only shows its own sim vehicles. Loopback, private, link-local,
    /// or IPv6 unique local only, as the old video test allowed, so a name cannot resolve
    /// anywhere.
    #[schema(value_type = Option<String>)]
    pub advertise_address: Option<IpAddr>,
}

impl SettingsDoc for VideoSettings {
    fn validate(self) -> Result<Self, Vec<SettingsFieldError>> {
        match self.advertise_address {
            Some(address) if !ops_video::video_address_allowed(address) => {
                Err(vec![SettingsFieldError::new(
                    "advertise_address",
                    SettingsFieldErrorCode::AddressNotAllowed,
                )])
            }
            _ => Ok(self),
        }
    }
}

/// Backups, exports, restore and retention.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BackupSettings {
    pub retention: RetentionSettings,
    /// A document saved without it reads as the default: on, without sortie archives.
    #[serde(default)]
    pub schedule: BackupSchedule,
}

/// Read by every backup tick, and by a backup a person starts without saying about archives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BackupSchedule {
    /// Back up once every 24 h. Off, a person can still back up.
    pub enabled: bool,
    /// Put the held sortie archive files in each backup.
    pub include_sortie_archives: bool,
}

impl Default for BackupSchedule {
    fn default() -> Self {
        BackupSchedule {
            enabled: true,
            include_sortie_archives: false,
        }
    }
}

impl SettingsDoc for BackupSettings {
    fn validate(self) -> Result<Self, Vec<SettingsFieldError>> {
        let retention = &self.retention;
        let mut errors = Vec::new();
        let mut bound = |field: &str, value: Option<u32>, range: std::ops::RangeInclusive<u32>| {
            if value.is_some_and(|value| !range.contains(&value)) {
                errors.push(
                    SettingsFieldError::new(field, SettingsFieldErrorCode::OutOfRange)
                        .with("min", *range.start())
                        .with("max", *range.end()),
                );
            }
        };
        bound(
            "retention.flight_events_days",
            retention.flight_events_days,
            FLIGHT_EVENTS_DAYS,
        );
        bound(
            "retention.audit_events_days",
            retention.audit_events_days,
            AUDIT_EVENTS_DAYS,
        );
        bound(
            "retention.disk_low_below_gib",
            Some(retention.disk_low_below_gib),
            DISK_LOW_BELOW_GIB,
        );
        if errors.is_empty() {
            Ok(self)
        } else {
            Err(errors)
        }
    }
}

pub const FLIGHT_EVENTS_DAYS: std::ops::RangeInclusive<u32> = 90..=3650;
pub const DEFAULT_FLIGHT_EVENTS_DAYS: u32 = 365;
pub const AUDIT_EVENTS_DAYS: std::ops::RangeInclusive<u32> = 365..=3650;
pub const DEFAULT_AUDIT_EVENTS_DAYS: u32 = 1095;
pub const DISK_LOW_BELOW_GIB: std::ops::RangeInclusive<u32> = 1..=1024;
pub const DEFAULT_DISK_LOW_BELOW_GIB: u32 = 20;

/// Read by every retention run at its start and by every disk-low check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RetentionSettings {
    /// GCS events and vehicle messages older than this many days are deleted, except those inside
    /// a held sortie's flight. 90 to 3650; `null` keeps them forever. Required, so leaving it out
    /// never means forever.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schema(required = true)]
    pub flight_events_days: Option<u32>,
    /// Audit rows older than this many days are deleted. 365 to 3650; `null` keeps them forever.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schema(required = true)]
    pub audit_events_days: Option<u32>,
    /// A notice is raised when the volume that holds `var` has less free space. 1 to 1024.
    pub disk_low_below_gib: u32,
}

impl Default for RetentionSettings {
    fn default() -> Self {
        RetentionSettings {
            flight_events_days: Some(DEFAULT_FLIGHT_EVENTS_DAYS),
            audit_events_days: Some(DEFAULT_AUDIT_EVENTS_DAYS),
            disk_low_below_gib: DEFAULT_DISK_LOW_BELOW_GIB,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SettingsFieldErrorCode {
    /// Not the field's type, a field the document does not have, or a field it needs left out.
    Malformed,
    Required,
    /// `params.max_chars` is the limit.
    TooLong,
    InvalidCharacters,
    /// Not an address this field may name.
    AddressNotAllowed,
    /// `params.min` and `params.max` are the bounds.
    OutOfRange,
}

/// One field that is not valid. `field` is its path in the document, such as `gcs_name` or
/// `profiles.0.host`; empty for the document itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SettingsFieldError {
    pub field: String,
    pub code: SettingsFieldErrorCode,
    #[schema(value_type = Object)]
    pub params: Params,
}

impl SettingsFieldError {
    pub fn new(field: &str, code: SettingsFieldErrorCode) -> SettingsFieldError {
        SettingsFieldError {
            field: field.to_owned(),
            code,
            params: Params::new(),
        }
    }

    pub fn with(mut self, name: &str, value: impl Into<Value>) -> SettingsFieldError {
        self.params.insert(name.to_owned(), value.into());
        self
    }
}

fn parse_doc<T: SettingsDoc>(doc: Value) -> Result<T, Vec<SettingsFieldError>> {
    let parsed: T = serde_path_to_error::deserialize(doc).map_err(|error| {
        let path = error.path().to_string();
        let field = if path == "." { String::new() } else { path };
        vec![SettingsFieldError {
            field,
            code: SettingsFieldErrorCode::Malformed,
            params: Params::new(),
        }]
    })?;
    parsed.validate()
}

/// A field whose value the change sets: its path, as in [`SettingsFieldError`], and both values.
/// `before` is `null` for a field the saved document did not have.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SettingsChange {
    pub field: String,
    #[schema(value_type = Object)]
    pub before: Value,
    #[schema(value_type = Object)]
    pub after: Value,
}

/// Leaf by leaf. An array is one leaf.
fn changes(before: &Value, after: &Value) -> Vec<SettingsChange> {
    fn walk(path: &str, before: &Value, after: &Value, out: &mut Vec<SettingsChange>) {
        match (before, after) {
            (Value::Object(old), Value::Object(new)) => {
                let mut keys: Vec<&String> = old.keys().chain(new.keys()).collect();
                keys.sort();
                keys.dedup();
                for key in keys {
                    let child = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    let missing = Value::Null;
                    walk(
                        &child,
                        old.get(key).unwrap_or(&missing),
                        new.get(key).unwrap_or(&missing),
                        out,
                    );
                }
            }
            _ if before == after => {}
            _ => out.push(SettingsChange {
                field: path.to_owned(),
                before: before.clone(),
                after: after.clone(),
            }),
        }
    }
    let mut out = Vec::new();
    walk("", before, after, &mut out);
    out
}

/// A section as saved. Version 0 is a section nobody has saved: its defaults.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SettingsView {
    pub version: u64,
    pub settings: SectionSettings,
}

/// A section to save, or to preview saving.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct SettingsWrite {
    /// The version the document was read at. The save is refused when the section has changed
    /// since.
    base_version: u64,
    /// Its `section` must be the one in the path.
    #[schema(value_type = SectionSettings)]
    settings: Value,
}

/// What saving would do, without saving. `changes` is empty when `errors` is not.
#[derive(Debug, Serialize, ToSchema)]
struct SettingsPreview {
    errors: Vec<SettingsFieldError>,
    changes: Vec<SettingsChange>,
}

/// The `params` of a 422 `invalid_settings` envelope.
#[derive(Debug, Serialize, ToSchema)]
struct InvalidSettings {
    errors: Vec<SettingsFieldError>,
}

/// The saved documents. Cheap to clone. The store must have [`MIGRATIONS`] applied.
#[derive(Clone)]
pub struct Settings {
    store: Store,
}

impl Settings {
    pub fn new(store: Store) -> Settings {
        Settings { store }
    }

    pub async fn read(&self, section: SettingsSection) -> Result<SettingsView, SettingsError> {
        let id = section.id();
        let (version, doc) = self
            .store
            .read(move |conn| saved(conn, &id).map_err(SettingsError::from))
            .await?;
        let settings = match doc {
            None => SectionSettings::defaults(section),
            Some(doc) => SectionSettings::parse(section, doc).map_err(|errors| {
                tracing::error!(?section, ?errors, "saved settings do not read back");
                SettingsError::Unreadable
            })?,
        };
        Ok(SettingsView { version, settings })
    }

    /// Saves `settings` if its section is still at `base_version`, and audits the change as
    /// `actor` in the same transaction. A document equal to the saved one changes nothing: the
    /// version stays and no row is written.
    pub async fn write(
        &self,
        actor: Actor,
        base_version: u64,
        settings: SectionSettings,
    ) -> Result<SettingsView, SettingsError> {
        let section = settings.section();
        let id = section.id();
        let after = settings.doc();
        let version = self
            .store
            .write(Durability::Critical, move |tx| {
                let (version, before) = saved(tx, &id)?;
                if version != base_version {
                    return Err(SettingsError::VersionConflict { current: version });
                }
                let before = before.unwrap_or_else(|| SectionSettings::defaults(section).doc());
                let changes = changes(&before, &after);
                if changes.is_empty() {
                    return Ok(version);
                }
                let next = version + 1;
                tx.execute(
                    "INSERT INTO settings (section, version, doc_json) VALUES (?1, ?2, ?3)
                     ON CONFLICT (section) DO UPDATE
                     SET version = excluded.version, doc_json = excluded.doc_json",
                    (&id, next.cast_signed(), after.to_string()),
                )
                .map_err(StoreError::from)?;
                let target = format!("{PLATFORM_API}/settings/{id}");
                let params = json!({ "section": id, "version": next, "changes": changes });
                record_audit(tx, &actor, PUT, &target, &params).map_err(StoreError::from)?;
                Ok(next)
            })
            .await?;
        Ok(SettingsView { version, settings })
    }

    async fn preview(
        &self,
        base_version: u64,
        section: SettingsSection,
        doc: Value,
    ) -> Result<SettingsPreview, SettingsError> {
        let id = section.id();
        let (version, before) = self
            .store
            .read(move |conn| saved(conn, &id).map_err(SettingsError::from))
            .await?;
        if version != base_version {
            return Err(SettingsError::VersionConflict { current: version });
        }
        Ok(match SectionSettings::parse(section, doc) {
            Err(errors) => SettingsPreview {
                errors,
                changes: Vec::new(),
            },
            Ok(settings) => {
                let before = before.unwrap_or_else(|| SectionSettings::defaults(section).doc());
                SettingsPreview {
                    errors: Vec::new(),
                    changes: changes(&before, &settings.doc()),
                }
            }
        })
    }
}

/// The saved version and document, or version 0 and none.
fn saved(conn: &Connection, id: &str) -> Result<(u64, Option<Value>), StoreError> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT version, doc_json FROM settings WHERE section = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((version, doc)) = row else {
        return Ok((0, None));
    };
    let bad = |error: String| {
        StoreError::from(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            error.into(),
        ))
    };
    let version = u64::try_from(version).map_err(|error| bad(error.to_string()))?;
    let doc = serde_json::from_str(&doc).map_err(|error| bad(error.to_string()))?;
    Ok((version, Some(doc)))
}

/// Takes the section from the path and checks the body names the same one.
fn section_doc(section: SettingsSection, mut settings: Value) -> Result<Value, SettingsError> {
    let named = settings
        .get("section")
        .cloned()
        .and_then(|named| serde_json::from_value::<SettingsSection>(named).ok());
    if named != Some(section) {
        return Err(SettingsError::SectionMismatch);
    }
    Ok(settings
        .get_mut("doc")
        .map(Value::take)
        .unwrap_or(Value::Null))
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Path)]
struct SectionPath {
    // Inline, since a parameter's schema reference is not collected into the document's
    // components. `SectionSettings["section"]` names the same ids.
    #[param(inline)]
    section: SettingsSection,
}

/// The sections the assistant may read. A section is left out until someone decides it holds
/// nothing a model should see, so a new section is never offered by default.
const ASSISTANT_SECTIONS: &[&str] = &[
    "general",
    "network",
    "map",
    "video",
    "notifications",
    "payload",
    "diagnostics",
];

pub fn routes(settings: Settings) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(get_settings),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::ReadWithin {
                    param: "section",
                    values: ASSISTANT_SECTIONS,
                },
            },
        )
        .route(
            simi_http::handler!(put_settings),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited(
                    "audited in the change's own transaction with what changed, so the row \
                     exists exactly when the change committed",
                ),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(preview_settings),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::NotAudited("changes nothing"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(settings)
}

/// A section's saved document, or its defaults at version 0.
#[utoipa::path(
    get,
    path = "/settings/{section}",
    params(SectionPath),
    responses((status = 200, body = SettingsView)),
)]
async fn get_settings(
    State(settings): State<Settings>,
    Path(SectionPath { section }): Path<SectionPath>,
) -> Result<Json<SettingsView>, ApiError> {
    Ok(Json(settings.read(section).await?))
}

/// Saves a section whole. Answers the saved document, normalized, and its version.
#[utoipa::path(
    put,
    path = "/settings/{section}",
    params(SectionPath),
    request_body = SettingsWrite,
    responses(
        (status = 200, body = SettingsView),
        (status = 409, description = "`settings_version_conflict`; `params.current_version` is the saved version"),
        (status = 422, description = "`invalid_settings`; `params` holds the field errors", body = InvalidSettings),
    ),
)]
async fn put_settings(
    actor: Actor,
    State(settings): State<Settings>,
    Path(SectionPath { section }): Path<SectionPath>,
    Json(body): Json<SettingsWrite>,
) -> Result<Json<SettingsView>, ApiError> {
    let doc = section_doc(section, body.settings)?;
    let parsed = SectionSettings::parse(section, doc).map_err(SettingsError::Invalid)?;
    Ok(Json(
        settings.write(actor, body.base_version, parsed).await?,
    ))
}

/// What saving the section would change, and the fields that are not valid, without saving.
#[utoipa::path(
    post,
    path = "/settings/{section}/preview",
    params(SectionPath),
    request_body = SettingsWrite,
    responses(
        (status = 200, body = SettingsPreview),
        (status = 409, description = "`settings_version_conflict`; `params.current_version` is the saved version"),
    ),
)]
async fn preview_settings(
    State(settings): State<Settings>,
    Path(SectionPath { section }): Path<SectionPath>,
    Json(body): Json<SettingsWrite>,
) -> Result<Json<SettingsPreview>, ApiError> {
    let doc = section_doc(section, body.settings)?;
    Ok(Json(
        settings.preview(body.base_version, section, doc).await?,
    ))
}

#[derive(Debug)]
pub enum SettingsError {
    Invalid(Vec<SettingsFieldError>),
    /// The section is at `current`, not the version the document was read at.
    VersionConflict {
        current: u64,
    },
    /// The body's `settings.section` is not the path's section.
    SectionMismatch,
    /// The saved document no longer reads as its section's type.
    Unreadable,
    StoreUnavailable,
}

impl From<StoreError> for SettingsError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "settings store failed");
        SettingsError::StoreUnavailable
    }
}

impl DomainError for SettingsError {
    fn code(&self) -> &'static str {
        match self {
            SettingsError::Invalid(_) => "invalid_settings",
            SettingsError::VersionConflict { .. } => "settings_version_conflict",
            SettingsError::SectionMismatch => "settings_section_mismatch",
            SettingsError::Unreadable => "settings_unreadable",
            SettingsError::StoreUnavailable => "store_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            SettingsError::Invalid(_) | SettingsError::SectionMismatch => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            SettingsError::VersionConflict { .. } => StatusCode::CONFLICT,
            SettingsError::Unreadable => StatusCode::INTERNAL_SERVER_ERROR,
            SettingsError::StoreUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            SettingsError::Invalid(errors) => {
                params.insert(
                    "errors".into(),
                    serde_json::to_value(errors).expect("field errors serialize"),
                );
            }
            SettingsError::VersionConflict { current } => {
                params.insert("current_version".into(), (*current).into());
            }
            SettingsError::SectionMismatch
            | SettingsError::Unreadable
            | SettingsError::StoreUnavailable => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    const PLAN: &str = include_str!("../../../../../docs/plan/simi-gcs.md");
    const WORKSPACE: &str = include_str!("../../../../../Cargo.toml");

    #[test]
    fn retention_contract_requires_every_field() {
        let schema = serde_json::to_value(<RetentionSettings as utoipa::PartialSchema>::schema())
            .expect("the schema serializes");
        let required: HashSet<&str> = schema["required"]
            .as_array()
            .expect("a required list")
            .iter()
            .map(|field| field.as_str().expect("a field name"))
            .collect();
        assert_eq!(
            required,
            HashSet::from([
                "flight_events_days",
                "audit_events_days",
                "disk_low_below_gib"
            ]),
        );
        let omitted = serde_json::from_value::<RetentionSettings>(json!({
            "audit_events_days": null, "disk_low_below_gib": 20,
        }));
        assert!(
            omitted.is_err(),
            "the server rejects what the contract requires"
        );
    }

    #[test]
    fn the_assistant_reads_only_listed_sections() {
        let listed: HashSet<SettingsSection> = ASSISTANT_SECTIONS
            .iter()
            .map(|id| serde_json::from_value(json!(id)).expect("a section id"))
            .collect();
        assert_eq!(listed.len(), ASSISTANT_SECTIONS.len());
        for kept in [
            SettingsSection::Security,
            SettingsSection::RtkSite,
            SettingsSection::Assistant,
            SettingsSection::Backup,
            SettingsSection::Audit,
        ] {
            assert!(!listed.contains(&kept), "{kept:?} is not for the assistant");
        }
    }

    #[test]
    fn every_section_has_owner() {
        assert_eq!(
            SettingsSection::ALL.len(),
            12,
            "the settings window has 12 sections"
        );
        let ids: HashSet<String> = SettingsSection::ALL.iter().map(|s| s.id()).collect();
        assert_eq!(ids.len(), 12);
        for &section in SettingsSection::ALL {
            let id = section.id();
            assert_eq!(
                serde_json::from_value::<SettingsSection>(json!(id)).unwrap(),
                section
            );
            let owner = section.owner();
            let member = WORKSPACE.contains(&format!("/{}\"", owner.krate));
            let planned = PLAN.contains(&format!("crates/{}/", owner.krate));
            assert!(
                member || planned,
                "{id}: owner crate {} is neither a workspace member nor planned",
                owner.krate
            );
            assert!(!owner.units.is_empty(), "{id} has no owner unit");
            for unit in owner.units {
                assert!(
                    PLAN.contains(&format!("#### {unit} ")),
                    "{id}: {unit} is not a unit of the plan"
                );
            }
            assert_eq!(SectionSettings::defaults(section).section(), section);
        }
    }

    #[test]
    fn a_document_is_parsed_as_its_sections_type_and_normalized() {
        let general = SectionSettings::parse(
            SettingsSection::General,
            json!({ "gcs_name": "  Field GCS 1 " }),
        )
        .unwrap();
        assert_eq!(
            general,
            SectionSettings::General(GeneralSettings {
                gcs_name: "Field GCS 1".into()
            })
        );
        let field_errors = |section, doc| SectionSettings::parse(section, doc).unwrap_err();
        assert_eq!(
            field_errors(SettingsSection::General, json!({ "gcs_name": "   " })),
            [SettingsFieldError::new(
                "gcs_name",
                SettingsFieldErrorCode::Required
            )]
        );
        assert_eq!(
            field_errors(
                SettingsSection::General,
                json!({ "gcs_name": "x".repeat(65) })
            ),
            [
                SettingsFieldError::new("gcs_name", SettingsFieldErrorCode::TooLong)
                    .with("max_chars", 64)
            ]
        );
        assert_eq!(
            field_errors(SettingsSection::General, json!({ "gcs_name": "a\u{7}b" })),
            [SettingsFieldError::new(
                "gcs_name",
                SettingsFieldErrorCode::InvalidCharacters
            )]
        );
        assert_eq!(
            field_errors(SettingsSection::General, json!({ "gcs_name": 7 })),
            [SettingsFieldError::new(
                "gcs_name",
                SettingsFieldErrorCode::Malformed
            )]
        );
        assert_eq!(
            field_errors(SettingsSection::Notifications, json!({ "url": "rtsp://x" })),
            [SettingsFieldError::new(
                "url",
                SettingsFieldErrorCode::Malformed
            )],
            "a section without fields takes only {{}}"
        );
        assert_eq!(
            field_errors(SettingsSection::General, json!([])),
            [SettingsFieldError::new(
                "",
                SettingsFieldErrorCode::Malformed
            )]
        );
    }

    #[test]
    fn a_video_address_must_be_one_no_name_can_hide() {
        let video = |address: &str| {
            SectionSettings::parse(
                SettingsSection::Video,
                json!({ "enabled": true, "advertise_address": address }),
            )
        };
        for allowed in [
            "127.0.0.1",
            "192.168.0.10",
            "10.1.2.3",
            "169.254.1.1",
            "::1",
            "fd00::5",
            "fe80::1",
        ] {
            assert!(video(allowed).is_ok(), "{allowed}");
        }
        for refused in ["8.8.8.8", "0.0.0.0", "::", "2001:db8::1", "224.0.0.1"] {
            assert_eq!(
                video(refused).unwrap_err(),
                [SettingsFieldError::new(
                    "advertise_address",
                    SettingsFieldErrorCode::AddressNotAllowed
                )],
                "{refused}"
            );
        }
    }

    #[test]
    fn airspace_age_defaults_to_28_days_and_is_bounded() {
        let parse = |doc| SectionSettings::parse(SettingsSection::Map, doc);
        let older = parse(json!({ "terrain": { "online_fallback": true } })).unwrap();
        let SectionSettings::Map(map) = older else {
            panic!("map settings");
        };
        assert_eq!(
            map.airspace.max_age_days, 28,
            "a document saved before G4-20 reads"
        );
        let with_days = |days: u32| {
            parse(json!({
                "terrain": { "online_fallback": true },
                "airspace": { "max_age_days": days },
            }))
        };
        assert!(with_days(1).is_ok());
        assert!(with_days(365).is_ok());
        for refused in [0, 366] {
            let errors = with_days(refused).unwrap_err();
            assert_eq!(errors[0].field, "airspace.max_age_days");
            assert_eq!(errors[0].code, SettingsFieldErrorCode::OutOfRange);
        }
    }

    #[test]
    fn field_analysis_defaults_and_bounds() {
        let parse = |doc| SectionSettings::parse(SettingsSection::Map, doc);
        let older = parse(json!({ "terrain": { "online_fallback": true } })).unwrap();
        let SectionSettings::Map(map) = older else {
            panic!("map settings");
        };
        assert_eq!(
            map.field_analysis.analyser(),
            ops_records::field_analysis::FieldAnalysisSettings {
                predictor: false,
                ..Default::default()
            },
            "a document saved before G6-20 reads as the defaults, the predictor off"
        );
        let with = |budget_s: u32, alt: [f64; 2]| {
            parse(json!({
                "terrain": { "online_fallback": true },
                "field_analysis": {
                    "auto": false,
                    "time_budget_s": budget_s,
                    "reshoot": {
                        "max_images": 200, "max_path_m": 3000.0, "max_time_s": 600.0,
                        "alt_agl_m": alt,
                    },
                },
            }))
        };
        let SectionSettings::Map(saved) = with(3600, [20.0, 120.0]).unwrap() else {
            panic!("map settings");
        };
        assert!(!saved.field_analysis.analyser().auto);
        assert_eq!(saved.field_analysis.analyser().time_budget_s, 3600);
        assert!(with(60, [5.0, 5.0]).is_ok());
        let fields = |errors: Vec<SettingsFieldError>| -> Vec<String> {
            errors.into_iter().map(|error| error.field).collect()
        };
        assert_eq!(
            fields(with(59, [20.0, 120.0]).unwrap_err()),
            ["field_analysis.time_budget_s"]
        );
        assert_eq!(
            fields(with(3601, [4.0, 120.0]).unwrap_err()),
            [
                "field_analysis.time_budget_s",
                "field_analysis.reshoot.alt_agl_m.0"
            ]
        );
        assert_eq!(
            fields(with(600, [50.0, 40.0]).unwrap_err()),
            ["field_analysis.reshoot.alt_agl_m.1"]
        );
    }

    #[test]
    fn field_analysis_settings_without_predictor_read() {
        let saved = |field_analysis: serde_json::Value| {
            let parsed = SectionSettings::parse(
                SettingsSection::Map,
                json!({
                    "terrain": { "online_fallback": true },
                    "field_analysis": field_analysis,
                }),
            );
            let SectionSettings::Map(map) = parsed.unwrap() else {
                panic!("map settings");
            };
            map.field_analysis
        };
        let before = json!({
            "auto": true,
            "time_budget_s": 600,
            "reshoot": {
                "max_images": 200, "max_path_m": 3000.0, "max_time_s": 600.0,
                "alt_agl_m": [20.0, 120.0],
            },
        });
        let older = saved(before.clone());
        assert!(
            !older.analyser().predictor,
            "a document saved before G6-21 leaves the predictor off: no gain was measured"
        );
        assert_eq!(
            serde_json::to_value(&older).unwrap()["predictor"],
            json!(false),
            "and saves the field"
        );
        let mut on = before.clone();
        on["predictor"] = json!(true);
        assert!(saved(on).analyser().predictor, "on reaches the analyser");
        let mut off = before;
        off["predictor"] = json!(false);
        assert!(!saved(off).analyser().predictor, "off reaches the analyser");
        assert!(!FieldAnalysisSettings::default().analyser().predictor);
    }

    #[test]
    fn changes_list_each_leaf_that_differs() {
        let before = json!({ "a": 1, "b": { "c": "x", "d": [1, 2] }, "gone": true });
        let after = json!({ "a": 1, "b": { "c": "y", "d": [1, 3] }, "new": 2 });
        let fields: Vec<(String, Value, Value)> = changes(&before, &after)
            .into_iter()
            .map(|change| (change.field, change.before, change.after))
            .collect();
        assert_eq!(
            fields,
            [
                ("b.c".into(), json!("x"), json!("y")),
                ("b.d".into(), json!([1, 2]), json!([1, 3])),
                ("gone".into(), json!(true), Value::Null),
                ("new".into(), Value::Null, json!(2)),
            ]
        );
        assert!(changes(&before, &before).is_empty());
    }

    #[test]
    fn the_body_must_name_the_paths_section() {
        let body = json!({ "section": "general", "doc": { "gcs_name": "A" } });
        assert_eq!(
            section_doc(SettingsSection::General, body.clone()).unwrap(),
            json!({ "gcs_name": "A" })
        );
        assert!(matches!(
            section_doc(SettingsSection::Map, body),
            Err(SettingsError::SectionMismatch)
        ));
    }
}
