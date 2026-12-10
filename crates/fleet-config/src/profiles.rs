//! Site profiles (spec FLT-17) and RTK profiles (FLT-18). A site profile holds what every
//! vehicle at one site shares: whether RTK is required and which caster, video, the naming
//! rule. An RTK profile holds an NTRIP caster and its account; its password lives only in
//! `gcs-secrets.json`, and responses say only whether one is set.
//!
//! Deleting a profile something uses never drops the reference silently. A site with
//! vehicles is deleted only with a place for them (another site or none); an RTK profile used
//! by sites only once the caller confirms that those sites lose it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_secrets::{Secret, SecretInfo, Secrets};
use simi_store::rusqlite::{self, OptionalExtension, Row, Transaction, params};
use simi_store::{Durability, Store};
use utoipa::ToSchema;

use crate::error::ProfileError;

macro_rules! profile_id {
    ($name:ident) => {
        /// A random UUID, so an id is never reused after a delete.
        #[derive(
            Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
        )]
        #[serde(try_from = "String", into = "String")]
        #[schema(value_type = String)]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: &str) -> Option<$name> {
                is_uuid(text).then(|| $name(text.to_owned()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub(crate) fn generate() -> $name {
                $name(random_uuid())
            }
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(text: String) -> Result<$name, &'static str> {
                $name::parse(&text).ok_or("not a lowercase UUID")
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.0
            }
        }
    };
}

profile_id!(SiteProfileId);
profile_id!(RtkProfileId);
profile_id!(WorkProfileId);

pub const DEFAULT_NTRIP_PORT: u16 = 2101;
pub const NAMING_PLACEHOLDER: &str = "{n}";
const MAX_NAME_CHARS: usize = 100;
const MAX_NAMING_CHARS: usize = 50;
const MAX_NOTES_CHARS: usize = 2000;
const MAX_PASSWORD_CHARS: usize = 200;

fn default_true() -> bool {
    true
}

fn default_naming() -> String {
    format!("Survey-{NAMING_PLACEHOLDER}")
}

fn default_port() -> u16 {
    DEFAULT_NTRIP_PORT
}

/// What an admin sends to create or replace a site profile.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SiteProfileDraft {
    pub name: String,
    #[serde(default)]
    pub rtk_required: bool,
    #[serde(default)]
    pub rtk_profile: Option<RtkProfileId>,
    #[serde(default = "default_true")]
    pub video_enabled: bool,
    /// Onboard recording.
    #[serde(default)]
    pub video_record: bool,
    /// The name suggested for a new vehicle at this site. `{n}` becomes a number.
    #[serde(default = "default_naming")]
    pub vehicle_naming: String,
    #[serde(default)]
    pub notes: String,
    /// The site new vehicles start at. Making one site the default makes no other site it.
    #[serde(default)]
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SiteProfile {
    pub id: SiteProfileId,
    pub name: String,
    pub rtk_required: bool,
    /// `None` with `rtk_required` means the site needs RTK and has no caster; readiness
    /// shows it.
    pub rtk_profile: Option<RtkProfileId>,
    pub video_enabled: bool,
    pub video_record: bool,
    pub vehicle_naming: String,
    pub notes: String,
    pub is_default: bool,
    /// The sysids of the vehicles at this site, ascending.
    pub vehicles: Vec<u8>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// What happens to the password on a create or replace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RtkPasswordChange {
    #[default]
    Keep,
    Set {
        #[schema(value_type = String, format = Password)]
        value: Secret,
    },
    Clear,
}

/// What an admin sends to create or replace an RTK profile.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RtkProfileDraft {
    pub name: String,
    /// A bare host name or address. `user:pass@host` is refused.
    pub caster: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub mountpoint: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub description: String,
    /// Write only. Left out, the stored password stays.
    #[serde(default)]
    pub password: RtkPasswordChange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RtkProfile {
    pub id: RtkProfileId,
    pub name: String,
    pub caster: String,
    pub port: u16,
    pub mountpoint: String,
    pub username: String,
    pub description: String,
    /// Whether a password is stored, never the password.
    pub password: Option<SecretInfo>,
    /// The site profiles that use this caster.
    pub sites: Vec<SiteProfileId>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Where the vehicles of a deleted site go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VehiclesGo {
    /// Refuse when the site has vehicles.
    Nowhere,
    To(SiteProfileId),
    /// The vehicles keep no site.
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SiteDeleted {
    /// The vehicles that were at the site.
    pub vehicles: Vec<u8>,
    pub moved_to: Option<SiteProfileId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RtkDeleted {
    /// The sites that used the profile and now have none.
    pub released_sites: Vec<SiteProfileId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct VehicleSite {
    pub sysid: u8,
    pub site_profile: Option<SiteProfileId>,
}

#[derive(Clone)]
pub struct Profiles {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    /// Locked across each write, so the secrets file and the tables change in one order.
    secrets: Secrets,
}

fn secret_key(id: &RtkProfileId) -> String {
    format!(
        "{}{}",
        simi_wire::config_digest::RTK_SECRET_PREFIX,
        id.as_str()
    )
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source works");
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    let hex = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

fn bad_column(at: usize, message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, message.into())
}

fn text_ok(value: &str, min: usize, max: usize) -> bool {
    let chars = value.chars().count();
    (min..=max).contains(&chars) && !value.chars().any(char::is_control)
}

/// Letters, digits, and `. _ : [ ] -`: an address, never `user:pass@host` or a URL.
fn host_ok(value: &str) -> bool {
    text_ok(value, 1, 253)
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:[]-".contains(c))
}

/// The characters the drone's config document allows for a mountpoint or account. A colon
/// would end the user name inside HTTP Basic credentials, so the account refuses it.
fn token_ok(value: &str, min: usize, max: usize) -> bool {
    text_ok(value, min, max)
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/@%+=~-".contains(c))
}

impl SiteProfileDraft {
    fn check(&self) -> Result<(), ProfileError> {
        let invalid = |field| Err(ProfileError::InvalidSiteProfile { field });
        if !text_ok(self.name.trim(), 1, MAX_NAME_CHARS) {
            return invalid("name");
        }
        if !text_ok(&self.vehicle_naming, 1, MAX_NAMING_CHARS)
            || !self.vehicle_naming.contains(NAMING_PLACEHOLDER)
        {
            return invalid("vehicle_naming");
        }
        if self.notes.chars().count() > MAX_NOTES_CHARS {
            return invalid("notes");
        }
        Ok(())
    }
}

impl RtkProfileDraft {
    fn check(&self) -> Result<(), ProfileError> {
        let invalid = |field| Err(ProfileError::InvalidRtkProfile { field });
        if !text_ok(self.name.trim(), 1, MAX_NAME_CHARS) {
            return invalid("name");
        }
        if !host_ok(&self.caster) {
            return invalid("caster");
        }
        if self.port == 0 {
            return invalid("port");
        }
        if !token_ok(&self.mountpoint, 1, 100) {
            return invalid("mountpoint");
        }
        if !token_ok(&self.username, 0, 100) {
            return invalid("username");
        }
        if self.description.chars().count() > MAX_NOTES_CHARS {
            return invalid("description");
        }
        if let RtkPasswordChange::Set { value } = &self.password
            && !text_ok(value.expose(), 1, MAX_PASSWORD_CHARS)
        {
            return invalid("password");
        }
        Ok(())
    }
}

const SITE_COLUMNS: &str = "id, name, rtk_required, rtk_profile, video_enabled, video_record, \
                            vehicle_naming, notes, is_default, created_at, updated_at";
const RTK_COLUMNS: &str =
    "id, name, caster, port, mountpoint, username, description, created_at, updated_at";

fn site_row(row: &Row<'_>) -> rusqlite::Result<SiteProfile> {
    let id: String = row.get(0)?;
    let rtk: Option<String> = row.get(3)?;
    Ok(SiteProfile {
        id: SiteProfileId::parse(&id).ok_or_else(|| bad_column(0, format!("id {id}")))?,
        name: row.get(1)?,
        rtk_required: row.get(2)?,
        rtk_profile: rtk
            .map(|rtk| RtkProfileId::parse(&rtk).ok_or_else(|| bad_column(3, format!("rtk {rtk}"))))
            .transpose()?,
        video_enabled: row.get(4)?,
        video_record: row.get(5)?,
        vehicle_naming: row.get(6)?,
        notes: row.get(7)?,
        is_default: row.get(8)?,
        vehicles: Vec::new(),
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn rtk_row(row: &Row<'_>) -> rusqlite::Result<RtkProfile> {
    let id: String = row.get(0)?;
    Ok(RtkProfile {
        id: RtkProfileId::parse(&id).ok_or_else(|| bad_column(0, format!("id {id}")))?,
        name: row.get(1)?,
        caster: row.get(2)?,
        port: row.get(3)?,
        mountpoint: row.get(4)?,
        username: row.get(5)?,
        description: row.get(6)?,
        password: None,
        sites: Vec::new(),
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

/// Every site profile with its vehicles, by name.
fn read_sites(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<SiteProfile>> {
    let mut vehicles: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut statement =
        conn.prepare("SELECT site_profile, sysid FROM vehicle_sites ORDER BY sysid")?;
    for row in statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, u8>(1)?))
    })? {
        let (site, sysid) = row?;
        vehicles.entry(site).or_default().push(sysid);
    }
    let mut statement = conn.prepare(&format!(
        "SELECT {SITE_COLUMNS} FROM site_profiles ORDER BY name"
    ))?;
    let sites = statement.query_map([], site_row)?;
    sites
        .map(|site| {
            let mut site = site?;
            site.vehicles = vehicles.remove(site.id.as_str()).unwrap_or_default();
            Ok(site)
        })
        .collect()
}

/// Every RTK profile with the sites that use it, by name, without password info.
fn read_rtks(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<RtkProfile>> {
    let mut sites: BTreeMap<String, Vec<SiteProfileId>> = BTreeMap::new();
    let mut statement = conn.prepare(
        "SELECT rtk_profile, id FROM site_profiles WHERE rtk_profile IS NOT NULL ORDER BY name",
    )?;
    for row in statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (rtk, site) = row?;
        let site =
            SiteProfileId::parse(&site).ok_or_else(|| bad_column(1, format!("id {site}")))?;
        sites.entry(rtk).or_default().push(site);
    }
    let mut statement = conn.prepare(&format!(
        "SELECT {RTK_COLUMNS} FROM rtk_profiles ORDER BY name"
    ))?;
    let rtks = statement.query_map([], rtk_row)?;
    rtks.map(|rtk| {
        let mut rtk = rtk?;
        rtk.sites = sites.remove(rtk.id.as_str()).unwrap_or_default();
        Ok(rtk)
    })
    .collect()
}

fn rtk_caster(tx: &Transaction<'_>, id: &RtkProfileId) -> rusqlite::Result<Option<(String, u16)>> {
    tx.query_row(
        "SELECT caster, port FROM rtk_profiles WHERE id = ?1",
        [id.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// Takes `sysid` off its site inside the caller's transaction, and answers the site it was at.
/// The vehicle registry deletes a vehicle with this, so a later vehicle under the same sysid
/// starts at no site rather than inheriting the old one's.
pub fn release_vehicle(
    tx: &Transaction<'_>,
    sysid: Sysid,
) -> rusqlite::Result<Option<SiteProfileId>> {
    let site: Option<String> = tx
        .query_row(
            "DELETE FROM vehicle_sites WHERE sysid = ?1 RETURNING site_profile",
            [sysid.get()],
            |row| row.get(0),
        )
        .optional()?;
    site.map(|id| SiteProfileId::parse(&id).ok_or_else(|| bad_column(0, format!("site {id}"))))
        .transpose()
}

fn exists(tx: &Transaction<'_>, table: &str, id: &str) -> rusqlite::Result<bool> {
    tx.query_row(
        &format!("SELECT 1 FROM {table} WHERE id = ?1"),
        [id],
        |_| Ok(()),
    )
    .optional()
    .map(|found| found.is_some())
}

fn name_taken(
    tx: &Transaction<'_>,
    table: &str,
    name: &str,
    other_than: &str,
) -> rusqlite::Result<bool> {
    tx.query_row(
        &format!("SELECT 1 FROM {table} WHERE name = ?1 COLLATE NOCASE AND id <> ?2"),
        [name, other_than],
        |_| Ok(()),
    )
    .optional()
    .map(|found| found.is_some())
}

/// Inserts or replaces the site row `id`, after the checks the tables cannot make with a
/// useful answer.
fn write_site(
    tx: &Transaction<'_>,
    id: &SiteProfileId,
    draft: &SiteProfileDraft,
    now: i64,
) -> Result<(), ProfileError> {
    let name = draft.name.trim();
    if name_taken(tx, "site_profiles", name, id.as_str())? {
        return Err(ProfileError::SiteProfileNameTaken);
    }
    if let Some(rtk) = &draft.rtk_profile
        && !exists(tx, "rtk_profiles", rtk.as_str())?
    {
        return Err(ProfileError::InvalidSiteProfile {
            field: "rtk_profile",
        });
    }
    if draft.is_default {
        tx.execute(
            "UPDATE site_profiles SET is_default = 0 WHERE is_default = 1 AND id <> ?1",
            [id.as_str()],
        )?;
    }
    tx.execute(
        &format!(
            "INSERT INTO site_profiles ({SITE_COLUMNS}) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10) \
             ON CONFLICT (id) DO UPDATE SET name = excluded.name, \
             rtk_required = excluded.rtk_required, rtk_profile = excluded.rtk_profile, \
             video_enabled = excluded.video_enabled, video_record = excluded.video_record, \
             vehicle_naming = excluded.vehicle_naming, notes = excluded.notes, \
             is_default = excluded.is_default, updated_at = excluded.updated_at"
        ),
        params![
            id.as_str(),
            name,
            draft.rtk_required,
            draft.rtk_profile.as_ref().map(RtkProfileId::as_str),
            draft.video_enabled,
            draft.video_record,
            draft.vehicle_naming,
            draft.notes,
            draft.is_default,
            now,
        ],
    )?;
    Ok(())
}

fn write_rtk(
    tx: &Transaction<'_>,
    id: &RtkProfileId,
    draft: &RtkProfileDraft,
    now: i64,
) -> Result<(), ProfileError> {
    let name = draft.name.trim();
    if name_taken(tx, "rtk_profiles", name, id.as_str())? {
        return Err(ProfileError::RtkProfileNameTaken);
    }
    tx.execute(
        &format!(
            "INSERT INTO rtk_profiles ({RTK_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8) \
             ON CONFLICT (id) DO UPDATE SET name = excluded.name, caster = excluded.caster, \
             port = excluded.port, mountpoint = excluded.mountpoint, \
             username = excluded.username, description = excluded.description, \
             updated_at = excluded.updated_at"
        ),
        params![
            id.as_str(),
            name,
            draft.caster,
            draft.port,
            draft.mountpoint,
            draft.username,
            draft.description,
            now,
        ],
    )?;
    Ok(())
}

impl Profiles {
    /// `store` must have `MIGRATIONS` applied. `secrets` is the process's handle on
    /// `var/gcs-secrets.json`. Passwords of RTK profiles that no longer exist, left by a delete
    /// that stopped half way, are removed here.
    pub async fn open(store: Store, secrets: Secrets) -> Result<Profiles, ProfileError> {
        let live: Vec<String> = store
            .read(|conn| {
                let mut statement = conn.prepare("SELECT id FROM rtk_profiles")?;
                let ids = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, ProfileError>(ids)
            })
            .await?;
        let prefix = simi_wire::config_digest::RTK_SECRET_PREFIX;
        let mut file = secrets.lock().await;
        let orphans: Vec<String> = file
            .keys_with_prefix(prefix)
            .filter(|key| !live.iter().any(|id| key[prefix.len()..] == *id))
            .map(str::to_owned)
            .collect();
        file.remove(&orphans).map_err(secrets_failed)?;
        drop(file);
        Ok(Profiles {
            inner: Arc::new(Inner { store, secrets }),
        })
    }

    pub fn routes(&self) -> simi_http::Routes {
        crate::routes::routes(self.clone())
    }

    pub async fn site_profiles(&self) -> Result<Vec<SiteProfile>, ProfileError> {
        self.inner
            .store
            .read(|conn| read_sites(conn).map_err(ProfileError::from))
            .await
    }

    pub async fn site_profile(&self, id: &SiteProfileId) -> Result<SiteProfile, ProfileError> {
        self.site_profiles()
            .await?
            .into_iter()
            .find(|site| site.id == *id)
            .ok_or(ProfileError::SiteProfileNotFound)
    }

    pub async fn create_site(&self, draft: SiteProfileDraft) -> Result<SiteProfile, ProfileError> {
        draft.check()?;
        let id = SiteProfileId::generate();
        let created = id.clone();
        let _write = self.inner.secrets.lock().await;
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                write_site(tx, &created, &draft, now_ms())
            })
            .await?;
        self.site_profile(&id).await
    }

    pub async fn update_site(
        &self,
        id: &SiteProfileId,
        draft: SiteProfileDraft,
    ) -> Result<SiteProfile, ProfileError> {
        draft.check()?;
        let updated = id.clone();
        let _write = self.inner.secrets.lock().await;
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                if !exists(tx, "site_profiles", updated.as_str())? {
                    return Err(ProfileError::SiteProfileNotFound);
                }
                write_site(tx, &updated, &draft, now_ms())
            })
            .await?;
        self.site_profile(id).await
    }

    pub async fn delete_site(
        &self,
        id: &SiteProfileId,
        vehicles_go: VehiclesGo,
    ) -> Result<SiteDeleted, ProfileError> {
        let id = id.clone();
        let _write = self.inner.secrets.lock().await;
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                if !exists(tx, "site_profiles", id.as_str())? {
                    return Err(ProfileError::SiteProfileNotFound);
                }
                let vehicles: Vec<u8> = tx
                    .prepare(
                        "SELECT sysid FROM vehicle_sites WHERE site_profile = ?1 ORDER BY sysid",
                    )?
                    .query_map([id.as_str()], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                let moved_to = match vehicles_go {
                    VehiclesGo::To(target) => {
                        if target == id || !exists(tx, "site_profiles", target.as_str())? {
                            return Err(ProfileError::InvalidSiteProfile {
                                field: "move_vehicles_to",
                            });
                        }
                        tx.execute(
                            "UPDATE vehicle_sites SET site_profile = ?1 WHERE site_profile = ?2",
                            [target.as_str(), id.as_str()],
                        )?;
                        Some(target)
                    }
                    VehiclesGo::Released => {
                        tx.execute(
                            "DELETE FROM vehicle_sites WHERE site_profile = ?1",
                            [id.as_str()],
                        )?;
                        None
                    }
                    VehiclesGo::Nowhere if !vehicles.is_empty() => {
                        return Err(ProfileError::SiteProfileInUse { vehicles });
                    }
                    VehiclesGo::Nowhere => None,
                };
                tx.execute("DELETE FROM site_profiles WHERE id = ?1", [id.as_str()])?;
                Ok(SiteDeleted { vehicles, moved_to })
            })
            .await
    }

    /// Puts vehicle `sysid` at `site`, or at no site.
    pub async fn assign(
        &self,
        sysid: Sysid,
        site: Option<SiteProfileId>,
    ) -> Result<VehicleSite, ProfileError> {
        let assigned = site.clone();
        let _write = self.inner.secrets.lock().await;
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                match &assigned {
                    Some(site) => {
                        if !exists(tx, "site_profiles", site.as_str())? {
                            return Err(ProfileError::SiteProfileNotFound);
                        }
                        tx.execute(
                            "INSERT INTO vehicle_sites (sysid, site_profile) VALUES (?1, ?2) \
                             ON CONFLICT (sysid) DO UPDATE SET site_profile = excluded.site_profile",
                            params![sysid.get(), site.as_str()],
                        )?;
                    }
                    None => {
                        tx.execute("DELETE FROM vehicle_sites WHERE sysid = ?1", [sysid.get()])?;
                    }
                }
                Ok::<_, ProfileError>(())
            })
            .await?;
        Ok(VehicleSite {
            sysid: sysid.get(),
            site_profile: site,
        })
    }

    pub async fn rtk_profiles(&self) -> Result<Vec<RtkProfile>, ProfileError> {
        let mut rtks = self
            .inner
            .store
            .read(|conn| read_rtks(conn).map_err(ProfileError::from))
            .await?;
        let secrets = self.inner.secrets.lock().await;
        for rtk in &mut rtks {
            rtk.password = secrets.info(&secret_key(&rtk.id));
        }
        Ok(rtks)
    }

    pub async fn rtk_profile(&self, id: &RtkProfileId) -> Result<RtkProfile, ProfileError> {
        self.rtk_profiles()
            .await?
            .into_iter()
            .find(|rtk| rtk.id == *id)
            .ok_or(ProfileError::RtkProfileNotFound)
    }

    /// The password is written before the row, so a profile never claims one it lacks.
    pub async fn create_rtk(&self, draft: RtkProfileDraft) -> Result<RtkProfile, ProfileError> {
        draft.check()?;
        let id = RtkProfileId::generate();
        let key = secret_key(&id);
        {
            let mut secrets = self.inner.secrets.lock().await;
            if let RtkPasswordChange::Set { value } = &draft.password {
                secrets.set(&key, value, now_ms()).map_err(secrets_failed)?;
            }
            let created = id.clone();
            let written = self
                .inner
                .store
                .write(Durability::Normal, move |tx| {
                    write_rtk(tx, &created, &draft, now_ms())
                })
                .await;
            if let Err(error) = written {
                if let Err(io) = secrets.remove(&[key]) {
                    tracing::warn!(error = %io, "an unused caster password stays until restart");
                }
                return Err(error);
            }
        }
        self.rtk_profile(&id).await
    }

    /// A new password is written before the row and put back if the row is refused, so a
    /// failed update changes nothing. Keeping a stored password while moving to another caster
    /// is refused, because the password would go to a host it was not given for.
    pub async fn update_rtk(
        &self,
        id: &RtkProfileId,
        draft: RtkProfileDraft,
    ) -> Result<RtkProfile, ProfileError> {
        draft.check()?;
        {
            let mut secrets = self.inner.secrets.lock().await;
            let key = secret_key(id);
            let before = secrets.snapshot();
            let keeps_password =
                draft.password == RtkPasswordChange::Keep && secrets.info(&key).is_some();
            match &draft.password {
                RtkPasswordChange::Keep => {}
                RtkPasswordChange::Set { value } => {
                    secrets.set(&key, value, now_ms()).map_err(secrets_failed)?;
                }
                RtkPasswordChange::Clear => secrets.remove(&[key]).map_err(secrets_failed)?,
            }
            let updated = id.clone();
            let written = self
                .inner
                .store
                .write(Durability::Normal, move |tx| {
                    let Some((caster, port)) = rtk_caster(tx, &updated)? else {
                        return Err(ProfileError::RtkProfileNotFound);
                    };
                    let moves = !caster.eq_ignore_ascii_case(&draft.caster) || port != draft.port;
                    if keeps_password && moves {
                        return Err(ProfileError::PasswordRequiredForNewHost);
                    }
                    write_rtk(tx, &updated, &draft, now_ms())
                })
                .await;
            if let Err(error) = written {
                if let Err(io) = secrets.restore(before) {
                    tracing::error!(error = %io, "the caster password changed but the profile did not");
                }
                return Err(error);
            }
        }
        self.rtk_profile(id).await
    }

    /// With sites using the profile, refuses unless `release_sites`; then those sites keep no
    /// RTK profile.
    pub async fn delete_rtk(
        &self,
        id: &RtkProfileId,
        release_sites: bool,
    ) -> Result<RtkDeleted, ProfileError> {
        let mut secrets = self.inner.secrets.lock().await;
        let deleted = id.clone();
        let released = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                if !exists(tx, "rtk_profiles", deleted.as_str())? {
                    return Err(ProfileError::RtkProfileNotFound);
                }
                let sites: Vec<SiteProfileId> = tx
                    .prepare("SELECT id FROM site_profiles WHERE rtk_profile = ?1 ORDER BY name")?
                    .query_map([deleted.as_str()], |row| {
                        let id: String = row.get(0)?;
                        SiteProfileId::parse(&id).ok_or_else(|| bad_column(0, format!("id {id}")))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                if !sites.is_empty() && !release_sites {
                    return Err(ProfileError::RtkProfileInUse { sites });
                }
                tx.execute(
                    "UPDATE site_profiles SET rtk_profile = NULL WHERE rtk_profile = ?1",
                    [deleted.as_str()],
                )?;
                tx.execute("DELETE FROM rtk_profiles WHERE id = ?1", [deleted.as_str()])?;
                Ok(sites)
            })
            .await?;
        if let Err(error) = secrets.remove(&[secret_key(id)]) {
            tracing::warn!(%error, "the deleted profile's password goes at the next start");
        }
        Ok(RtkDeleted {
            released_sites: released,
        })
    }

    /// The site vehicle `sysid` works at and the site's RTK profile, if it names one.
    pub(crate) async fn site_of(
        &self,
        sysid: Sysid,
    ) -> Result<Option<(SiteProfile, Option<RtkProfile>)>, ProfileError> {
        let Some(site) = self
            .site_profiles()
            .await?
            .into_iter()
            .find(|site| site.vehicles.contains(&sysid.get()))
        else {
            return Ok(None);
        };
        let rtk = match &site.rtk_profile {
            Some(id) => Some(self.rtk_profile(id).await?),
            None => None,
        };
        Ok(Some((site, rtk)))
    }

    /// A stored secret by its `secret://` reference, and its version.
    /// The process's secrets file. Lock it across a change that must not interleave with a
    /// profile write.
    pub(crate) fn secrets(&self) -> &Secrets {
        &self.inner.secrets
    }

    pub(crate) async fn secret(&self, reference: &str) -> Option<(Secret, SecretInfo)> {
        let file = self.inner.secrets.lock().await;
        Some((file.get(reference)?, file.info(reference)?))
    }

    /// The profile and its stored password, for the caster test.
    pub async fn caster(
        &self,
        id: &RtkProfileId,
    ) -> Result<(RtkProfile, Option<Secret>), ProfileError> {
        let profile = self.rtk_profile(id).await?;
        let password = self.inner.secrets.lock().await.get(&secret_key(id));
        Ok((profile, password))
    }
}

#[expect(clippy::needless_pass_by_value, reason = "a map_err callback")]
fn secrets_failed(error: std::io::Error) -> ProfileError {
    tracing::error!(%error, "could not write the secrets file");
    ProfileError::Internal
}
