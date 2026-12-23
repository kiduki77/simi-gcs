//! A held sortie's flight data in the derived cache (spec REC-06, REC-08): its time series copied
//! out of the channel files, and the facts its event file states. Requests read these rows; only
//! the filler reads the archive.
//!
//! A sample's time is UTC. A GPS UTC stamp is taken as it is; an FC boot stamp is moved to UTC by
//! the boot epoch the vehicle wrote into `channels/index.json`. A sample neither can place is left
//! out, never read on another clock. A value the vehicle did not have is `None`, never made up.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use simi_store::StoreError;
use simi_store::rusqlite::{Connection, OptionalExtension, Transaction, params};
use utoipa::ToSchema;

use crate::cache::{CacheWrite, DeriveError, DerivedStep};
use crate::index::{Holding, IndexedSortie, SortieKey, generation_column};

pub const EVENTS_FILE: &str = "events.jsonl";
/// The recorder's channel window, which names the FC boot epoch.
pub const CHANNEL_INDEX_FILE: &str = "channels/index.json";
const MISSION_CURRENT_FILE: &str = "channels/mission.current.jsonl";
/// A channel line is a few hundred bytes. A longer line is skipped, so a file with no newlines
/// cannot fill memory.
const MAX_LINE_BYTES: u64 = 64 * 1024;
const MAX_INDEX_BYTES: u64 = 4 * 1024 * 1024;
const MISSION_MODE: &str = "auto_mission";
const REACHED: &str = "mission.item_reached";
const ACK_OK: [&str; 2] = ["ACCEPTED", "IN_PROGRESS"];

/// The channels a sortie's copy keeps, by the drone's channel file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChannelName {
    Position,
    Attitude,
    Velocity,
    Status,
    Battery,
    Gnss,
}

impl ChannelName {
    pub const ALL: [ChannelName; 6] = [
        ChannelName::Position,
        ChannelName::Attitude,
        ChannelName::Velocity,
        ChannelName::Status,
        ChannelName::Battery,
        ChannelName::Gnss,
    ];

    pub fn file(self) -> &'static str {
        match self {
            ChannelName::Position => "channels/vehicle.position.jsonl",
            ChannelName::Attitude => "channels/vehicle.attitude.jsonl",
            ChannelName::Velocity => "channels/vehicle.velocity.jsonl",
            ChannelName::Status => "channels/vehicle.status.jsonl",
            ChannelName::Battery => "channels/battery.0.jsonl",
            ChannelName::Gnss => "channels/gnss.0.quality.jsonl",
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ChannelName::Position => "position",
            ChannelName::Attitude => "attitude",
            ChannelName::Velocity => "velocity",
            ChannelName::Status => "status",
            ChannelName::Battery => "battery",
            ChannelName::Gnss => "gnss",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|name| name.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PositionSample {
    /// UTC milliseconds.
    pub t_ms: i64,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// Above where the vehicle armed.
    pub alt_rel_m: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AttitudeSample {
    pub t_ms: i64,
    pub roll_rad: Option<f64>,
    pub pitch_rad: Option<f64>,
    pub yaw_rad: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct VelocitySample {
    pub t_ms: i64,
    /// Horizontal, from the north and east components.
    pub ground_speed_m_s: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StatusSample {
    pub t_ms: i64,
    pub armed: Option<bool>,
    /// The vehicle's mode name, as the drone reports it.
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct BatterySample {
    pub t_ms: i64,
    pub voltage_v: Option<f64>,
    pub remaining_pct: Option<f64>,
}

/// The GNSS fix the drone reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GnssFix {
    NoGps,
    NoFix,
    #[serde(rename = "2d")]
    Fix2d,
    #[serde(rename = "3d")]
    Fix3d,
    Dgps,
    RtkFloat,
    RtkFixed,
    Static,
    Ppp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct GnssSample {
    pub t_ms: i64,
    /// `None` when the drone sent none, or a word this GCS does not know.
    pub fix: Option<GnssFix>,
    pub satellites: Option<i64>,
}

/// One channel's samples, in file order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "name", content = "samples", rename_all = "snake_case")]
pub enum ChannelSeries {
    Position(Vec<PositionSample>),
    Attitude(Vec<AttitudeSample>),
    Velocity(Vec<VelocitySample>),
    Status(Vec<StatusSample>),
    Battery(Vec<BatterySample>),
    Gnss(Vec<GnssSample>),
}

impl ChannelSeries {
    pub fn len(&self) -> usize {
        match self {
            ChannelSeries::Position(s) => s.len(),
            ChannelSeries::Attitude(s) => s.len(),
            ChannelSeries::Velocity(s) => s.len(),
            ChannelSeries::Status(s) => s.len(),
            ChannelSeries::Battery(s) => s.len(),
            ChannelSeries::Gnss(s) => s.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every `stride`th sample from the first.
    pub(crate) fn thinned(self, stride: usize) -> Self {
        fn every<T>(samples: Vec<T>, stride: usize) -> Vec<T> {
            samples.into_iter().step_by(stride).collect()
        }
        match self {
            ChannelSeries::Position(s) => ChannelSeries::Position(every(s, stride)),
            ChannelSeries::Attitude(s) => ChannelSeries::Attitude(every(s, stride)),
            ChannelSeries::Velocity(s) => ChannelSeries::Velocity(every(s, stride)),
            ChannelSeries::Status(s) => ChannelSeries::Status(every(s, stride)),
            ChannelSeries::Battery(s) => ChannelSeries::Battery(every(s, stride)),
            ChannelSeries::Gnss(s) => ChannelSeries::Gnss(every(s, stride)),
        }
    }
}

/// Whether the sortie holds normalized channel files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChannelState {
    Present,
    /// The GCS chose not to take them.
    NotDownloaded,
    /// A record from before channels: only a tlog, which the GCS does not read.
    LegacyWithoutChannels,
}

/// One line of the vehicle's event file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct VehicleEvent {
    /// UTC milliseconds.
    pub at_ms: i64,
    /// The drone's event name, such as `fc.mode_changed`.
    pub name: String,
    /// One line to show.
    pub label: String,
    pub detail: String,
    /// The STATUSTEXT severity of an `fc.message`.
    pub severity: Option<i64>,
    /// A refused command's result.
    pub error_code: Option<String>,
}

/// The vehicle reported reaching a mission item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ItemReached {
    pub at_ms: i64,
    /// The wire seq. ArduPilot's seq 0 is home, so its plan step i is seq i + 1; PX4's is i.
    pub seq: i64,
}

/// What the sortie's own files state about the flight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VehicleFacts {
    pub channel_state: ChannelState,
    /// In time order.
    pub events: Vec<VehicleEvent>,
    /// A seq repeated back to back is one arrival: PX4 repeats it about once a second.
    pub reaches: Vec<ItemReached>,
    /// The seqs the vehicle's current mission item went through.
    pub mission_seqs: Vec<i64>,
    /// `None` when neither the events nor the status channel can tell.
    pub flew_mission: Option<bool>,
}

/// The [`DerivedStep`] that writes `sortie_series` and `channel_copies`.
pub struct SeriesStep;

impl DerivedStep for SeriesStep {
    fn name(&self) -> &'static str {
        "series"
    }

    fn version(&self) -> u32 {
        1
    }

    fn schema(&self) -> &'static str {
        "CREATE TABLE sortie_series (
             device_id TEXT NOT NULL,
             sortie_id TEXT NOT NULL,
             generation INTEGER NOT NULL,
             facts_json TEXT NOT NULL,
             PRIMARY KEY (device_id, sortie_id)
         ) WITHOUT ROWID;
         CREATE TABLE channel_copies (
             device_id TEXT NOT NULL,
             sortie_id TEXT NOT NULL,
             generation INTEGER NOT NULL,
             channel TEXT NOT NULL,
             total INTEGER NOT NULL,
             samples_json TEXT NOT NULL,
             PRIMARY KEY (device_id, sortie_id, channel)
         ) WITHOUT ROWID;"
    }

    fn derive(&self, sortie: &IndexedSortie, dir: &Path) -> Result<CacheWrite, DeriveError> {
        let held = |path: &str| sortie.files.iter().any(|file| file.path == path);
        let open = |path: &str| -> Result<Option<File>, DeriveError> {
            if !held(path) {
                return Ok(None);
            }
            let full = dir.join(path);
            File::open(&full)
                .map(Some)
                .map_err(|error| DeriveError(format!("{}: {error}", full.display())))
        };
        let failed = |path: &str, error: std::io::Error| {
            DeriveError(format!("{}: {error}", dir.join(path).display()))
        };
        let epoch = match open(CHANNEL_INDEX_FILE)? {
            Some(file) => boot_epoch(file).map_err(|error| failed(CHANNEL_INDEX_FILE, error))?,
            None => None,
        };
        let mut channels = Vec::new();
        for name in ChannelName::ALL {
            if let Some(file) = open(name.file())? {
                let series = read_channel(name, BufReader::new(file), epoch)
                    .map_err(|error| failed(name.file(), error))?;
                channels.push(series);
            }
        }
        let (events, reaches, mission_mode_seen) = match open(EVENTS_FILE)? {
            Some(file) => read_events(BufReader::new(file), epoch)
                .map_err(|error| failed(EVENTS_FILE, error))?,
            None => (Vec::new(), Vec::new(), false),
        };
        let mut mission_seqs = Vec::new();
        if let Some(file) = open(MISSION_CURRENT_FILE)? {
            each_sample(BufReader::new(file), epoch, |_, values| {
                if let Some(seq) = int(values.get("seq"))
                    && !mission_seqs.contains(&seq)
                {
                    mission_seqs.push(seq);
                }
            })
            .map_err(|error| failed(MISSION_CURRENT_FILE, error))?;
        }
        mission_seqs.sort_unstable();
        let status_shows_mission = channels.iter().find_map(|series| match series {
            ChannelSeries::Status(samples) => Some(
                samples
                    .iter()
                    .any(|sample| sample.mode.as_deref() == Some(MISSION_MODE)),
            ),
            _ => None,
        });
        let facts = VehicleFacts {
            channel_state: channel_state(sortie),
            events,
            flew_mission: if mission_mode_seen || !reaches.is_empty() {
                Some(true)
            } else {
                status_shows_mission
            },
            reaches,
            mission_seqs,
        };
        let facts_json = serde_json::to_string(&facts).map_err(|e| DeriveError(e.to_string()))?;
        let copies: Vec<(&'static str, i64, String)> = channels
            .iter()
            .map(|series| {
                let name = match series {
                    ChannelSeries::Position(_) => ChannelName::Position,
                    ChannelSeries::Attitude(_) => ChannelName::Attitude,
                    ChannelSeries::Velocity(_) => ChannelName::Velocity,
                    ChannelSeries::Status(_) => ChannelName::Status,
                    ChannelSeries::Battery(_) => ChannelName::Battery,
                    ChannelSeries::Gnss(_) => ChannelName::Gnss,
                };
                serde_json::to_string(series)
                    .map(|json| (name.as_str(), series.len() as i64, json))
                    .map_err(|e| DeriveError(e.to_string()))
            })
            .collect::<Result<_, _>>()?;
        let generation = generation_column(sortie.row.generation)
            .map_err(|error| DeriveError(error.to_string()))?;
        let device = sortie.row.key.device.as_str().to_owned();
        let id = sortie.row.key.sortie.as_str().to_owned();
        Ok(Box::new(move |tx| {
            tx.execute(
                "DELETE FROM channel_copies WHERE device_id = ?1 AND sortie_id = ?2",
                params![device, id],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO sortie_series (device_id, sortie_id, generation, facts_json)
                 VALUES (?1, ?2, ?3, ?4)",
                params![device, id, generation, facts_json],
            )?;
            for (channel, total, json) in &copies {
                tx.execute(
                    "INSERT INTO channel_copies (device_id, sortie_id, generation, channel, total,
                         samples_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![device, id, generation, channel, total, json],
                )?;
            }
            Ok(())
        }))
    }

    fn forget(&self, tx: &Transaction<'_>, key: &SortieKey) -> Result<(), StoreError> {
        let key = params![key.device.as_str(), key.sortie.as_str()];
        tx.execute(
            "DELETE FROM sortie_series WHERE device_id = ?1 AND sortie_id = ?2",
            key,
        )?;
        tx.execute(
            "DELETE FROM channel_copies WHERE device_id = ?1 AND sortie_id = ?2",
            key,
        )?;
        Ok(())
    }
}

/// The facts derived for `sortie` at its held generation. `None` until the filler derives them.
pub(crate) fn facts(
    conn: &Connection,
    sortie: &IndexedSortie,
) -> Result<Option<VehicleFacts>, StoreError> {
    let text: Option<String> = conn
        .query_row(
            "SELECT facts_json FROM sortie_series
             WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3",
            params![
                sortie.row.key.device.as_str(),
                sortie.row.key.sortie.as_str(),
                generation_column(sortie.row.generation)?
            ],
            |row| row.get(0),
        )
        .optional()?;
    text.map(|text| {
        serde_json::from_str(&text).map_err(|error| {
            StoreError::from(simi_store::rusqlite::Error::FromSqlConversionFailure(
                0,
                simi_store::rusqlite::types::Type::Text,
                Box::new(error),
            ))
        })
    })
    .transpose()
}

/// One channel's copy for `sortie` at its held generation, when the sortie holds that channel.
pub(crate) fn channel(
    conn: &Connection,
    sortie: &IndexedSortie,
    name: ChannelName,
) -> Result<Option<ChannelSeries>, StoreError> {
    let text: Option<String> = conn
        .query_row(
            "SELECT samples_json FROM channel_copies
             WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3 AND channel = ?4",
            params![
                sortie.row.key.device.as_str(),
                sortie.row.key.sortie.as_str(),
                generation_column(sortie.row.generation)?,
                name.as_str()
            ],
            |row| row.get(0),
        )
        .optional()?;
    text.map(|text| {
        serde_json::from_str(&text).map_err(|error| {
            StoreError::from(simi_store::rusqlite::Error::FromSqlConversionFailure(
                0,
                simi_store::rusqlite::types::Type::Text,
                Box::new(error),
            ))
        })
    })
    .transpose()
}

fn channel_state(sortie: &IndexedSortie) -> ChannelState {
    if sortie
        .files
        .iter()
        .any(|file| file.role == "channel" || file.role == "channel_index")
    {
        ChannelState::Present
    } else if sortie.row.holding == Holding::Some {
        ChannelState::NotDownloaded
    } else {
        ChannelState::LegacyWithoutChannels
    }
}

/// The FC boot epoch `channels/index.json` names, `None` when it names none or does not parse.
pub(crate) fn boot_epoch(file: File) -> std::io::Result<Option<i64>> {
    let mut text = Vec::new();
    file.take(MAX_INDEX_BYTES).read_to_end(&mut text)?;
    let Ok(Value::Object(index)) = serde_json::from_slice::<Value>(&text) else {
        return Ok(None);
    };
    Ok(int(index
        .get("window")
        .and_then(|w| w.get("fc_boot_epoch_ns"))))
}

/// Whether a reach or mode change in the event file `reader` holds carries a stamp only the FC
/// boot epoch could place.
pub(crate) fn mission_events_undated(reader: impl BufRead) -> std::io::Result<bool> {
    let mut undated = false;
    each_line(reader, |raw| {
        let name = raw.get("name").and_then(Value::as_str);
        if matches!(name, Some(REACHED | "fc.mode_changed"))
            && utc_ns(raw.get("at"), None, None).is_none()
        {
            undated = true;
        }
    })?;
    Ok(undated)
}

/// Calls `line` with each JSON object line of `reader`, skipping blank, malformed and overlong
/// lines.
pub(crate) fn each_line(
    mut reader: impl BufRead,
    mut line: impl FnMut(Map<String, Value>),
) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let read = (&mut reader)
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        if buffer.last() != Some(&b'\n') && read as u64 > MAX_LINE_BYTES {
            reader.skip_until(b'\n')?;
            continue;
        }
        if let Ok(Value::Object(object)) = serde_json::from_slice(&buffer) {
            line(object);
        }
    }
}

/// Calls `sample` with the UTC milliseconds and values of each sample `epoch` can place.
fn each_sample(
    reader: impl BufRead,
    epoch: Option<i64>,
    mut sample: impl FnMut(i64, &Map<String, Value>),
) -> std::io::Result<()> {
    each_line(reader, |raw| {
        let Some(Value::Object(values)) = raw.get("v") else {
            return;
        };
        if let Some(at_ns) = utc_ns(raw.get("t"), raw.get("fc_boot_ns"), epoch) {
            sample(at_ns.div_euclid(1_000_000), values);
        }
    })
}

/// A stamp in UTC nanoseconds. GPS UTC as it is; an FC boot time plus the boot epoch.
pub(crate) fn utc_ns(
    stamp: Option<&Value>,
    fc_boot_ns: Option<&Value>,
    epoch: Option<i64>,
) -> Option<i64> {
    let Some(Value::Object(stamp)) = stamp else {
        return None;
    };
    let t_ns = int(stamp.get("t_ns"));
    let domain = stamp.get("domain").and_then(Value::as_str);
    if domain == Some("gps_utc")
        && let Some(t_ns) = t_ns
    {
        return Some(t_ns);
    }
    let epoch = epoch?;
    if let Some(boot) = int(fc_boot_ns) {
        return epoch.checked_add(boot);
    }
    match (domain, t_ns) {
        (Some("fc_boot"), Some(t_ns)) => epoch.checked_add(t_ns),
        _ => None,
    }
}

fn int(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64)
}

fn float(value: Option<&Value>) -> Option<f64> {
    value
        .filter(|value| value.is_number())
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn text(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_owned)
}

fn read_channel(
    name: ChannelName,
    reader: impl BufRead,
    epoch: Option<i64>,
) -> std::io::Result<ChannelSeries> {
    let mut series = match name {
        ChannelName::Position => ChannelSeries::Position(Vec::new()),
        ChannelName::Attitude => ChannelSeries::Attitude(Vec::new()),
        ChannelName::Velocity => ChannelSeries::Velocity(Vec::new()),
        ChannelName::Status => ChannelSeries::Status(Vec::new()),
        ChannelName::Battery => ChannelSeries::Battery(Vec::new()),
        ChannelName::Gnss => ChannelSeries::Gnss(Vec::new()),
    };
    each_sample(reader, epoch, |t_ms, v| match &mut series {
        ChannelSeries::Position(samples) => samples.push(PositionSample {
            t_ms,
            lat: float(v.get("lat")),
            lon: float(v.get("lon")),
            alt_rel_m: float(v.get("alt_rel_m")),
        }),
        ChannelSeries::Attitude(samples) => {
            let (roll_rad, pitch_rad, yaw_rad) = match euler(v.get("q")) {
                Some((roll, pitch, yaw)) => (Some(roll), Some(pitch), Some(yaw)),
                None => (None, None, None),
            };
            samples.push(AttitudeSample {
                t_ms,
                roll_rad,
                pitch_rad,
                yaw_rad,
            });
        }
        ChannelSeries::Velocity(samples) => samples.push(VelocitySample {
            t_ms,
            ground_speed_m_s: float(v.get("vn"))
                .zip(float(v.get("ve")))
                .map(|(vn, ve)| vn.hypot(ve)),
        }),
        ChannelSeries::Status(samples) => samples.push(StatusSample {
            t_ms,
            armed: v.get("armed").and_then(Value::as_bool),
            mode: text(v.get("mode")),
        }),
        ChannelSeries::Battery(samples) => samples.push(BatterySample {
            t_ms,
            voltage_v: float(v.get("voltage_v")),
            remaining_pct: float(v.get("remaining_pct")),
        }),
        ChannelSeries::Gnss(samples) => samples.push(GnssSample {
            t_ms,
            fix: v
                .get("fix_type")
                .and_then(|fix| GnssFix::deserialize(fix).ok()),
            satellites: int(v.get("satellites")),
        }),
    })?;
    Ok(series)
}

/// Roll, pitch and yaw of a `[w, x, y, z]` quaternion.
fn euler(q: Option<&Value>) -> Option<(f64, f64, f64)> {
    let Some(Value::Array(parts)) = q else {
        return None;
    };
    let [w, x, y, z] = parts.as_slice() else {
        return None;
    };
    let (w, x, y, z) = (
        float(Some(w))?,
        float(Some(x))?,
        float(Some(y))?,
        float(Some(z))?,
    );
    let roll = (2.0 * (w * x + y * z)).atan2(1.0 - 2.0 * (x * x + y * y));
    let pitch = (2.0 * (w * y - z * x)).clamp(-1.0, 1.0).asin();
    let yaw = (2.0 * (w * z + x * y)).atan2(1.0 - 2.0 * (y * y + z * z));
    Some((roll, pitch, yaw))
}

type Events = (Vec<VehicleEvent>, Vec<ItemReached>, bool);

fn read_events(reader: impl BufRead, epoch: Option<i64>) -> std::io::Result<Events> {
    let mut events = Vec::new();
    let mut reaches: Vec<ItemReached> = Vec::new();
    let mut mission_mode_seen = false;
    each_line(reader, |raw| {
        let Some(name) = raw.get("name").and_then(Value::as_str) else {
            return;
        };
        let Some(at_ms) = utc_ns(raw.get("at"), None, epoch).map(|ns| ns.div_euclid(1_000_000))
        else {
            return;
        };
        let empty = Map::new();
        let detail = match raw.get("detail") {
            Some(Value::Object(detail)) => detail,
            _ => &empty,
        };
        if name == REACHED {
            if let Some(seq) = int(detail.get("seq"))
                && reaches.last().is_none_or(|last| last.seq != seq)
            {
                reaches.push(ItemReached { at_ms, seq });
            }
            return;
        }
        if name == "fc.mode_changed"
            && detail.get("current").and_then(Value::as_str) == Some(MISSION_MODE)
        {
            mission_mode_seen = true;
        }
        let (label, text, severity, error_code) = describe(name, detail);
        events.push(VehicleEvent {
            at_ms,
            name: name.to_owned(),
            label,
            detail: text,
            severity,
            error_code,
        });
    })?;
    events.sort_by_key(|event| event.at_ms);
    Ok((events, reaches, mission_mode_seen))
}

/// The old `_describe`: a label, a detail, a severity and an error code for one event.
fn describe(
    name: &str,
    detail: &Map<String, Value>,
) -> (String, String, Option<i64>, Option<String>) {
    let shown = |key: &str| match detail.get(key) {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    };
    let text_of = |key: &str| match detail.get(key) {
        None => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    match name {
        "fc.message" => (
            text_of("text"),
            String::new(),
            int(detail.get("severity")),
            None,
        ),
        "fc.mode_changed" => (
            format!("{} → {}", shown("previous"), shown("current")),
            String::new(),
            None,
            None,
        ),
        "fc.failsafe" => {
            let active = detail.get("active").is_some_and(|active| match active {
                Value::Bool(flag) => *flag,
                Value::Null => false,
                Value::Number(n) => n.as_f64() != Some(0.0),
                Value::String(s) => !s.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(o) => !o.is_empty(),
            });
            let state = if active { "on" } else { "off" };
            (
                format!("{} {state}", shown("kind")),
                text_of("text"),
                None,
                None,
            )
        }
        "fc.command_ack" => {
            let result = text(detail.get("result"));
            let error = result
                .clone()
                .filter(|result| !ACK_OK.contains(&result.as_str()));
            (
                format!(
                    "{}: {}",
                    shown("command_name"),
                    result.as_deref().unwrap_or("None")
                ),
                String::new(),
                None,
                error,
            )
        }
        "fc.command_seen" => (
            match detail.get("command_name") {
                None => name.to_owned(),
                Some(_) => text_of("command_name"),
            },
            String::new(),
            None,
            None,
        ),
        _ => (
            name.to_owned(),
            if detail.is_empty() {
                String::new()
            } else {
                Value::Object(detail.clone()).to_string()
            },
            None,
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(name: ChannelName, text: &str, epoch: Option<i64>) -> ChannelSeries {
        read_channel(name, text.as_bytes(), epoch).unwrap()
    }

    #[test]
    fn a_sample_is_placed_on_utc_or_left_out() {
        let text = concat!(
            "{\"t\":{\"t_ns\":1700000000123456789,\"domain\":\"gps_utc\"},\"v\":{\"lat\":37.5,\"lon\":127.0,\"alt_rel_m\":10}}\n",
            "{\"t\":{\"t_ns\":5000000000,\"domain\":\"fc_boot\"},\"fc_boot_ns\":5000000000,\"v\":{\"lat\":37.6,\"lon\":null}}\n",
            "{\"t\":{\"t_ns\":5,\"domain\":\"companion_monotonic\"},\"v\":{\"lat\":1,\"lon\":2}}\n",
            "{\"t\":1765000000.5,\"fc_boot_ns\":1000,\"v\":{\"lat\":1,\"lon\":2}}\n",
            "not json\n",
            "{\"t\":{\"t_ns\":1,\"domain\":\"gps_utc\"},\"v\":[1]}\n",
        );
        let ChannelSeries::Position(placed) = samples(ChannelName::Position, text, None) else {
            unreachable!()
        };
        assert_eq!(
            placed.len(),
            1,
            "only the GPS UTC sample has a time without an epoch"
        );
        assert_eq!(placed[0].t_ms, 1_700_000_000_123);
        assert_eq!(placed[0].alt_rel_m, Some(10.0));

        let ChannelSeries::Position(placed) =
            samples(ChannelName::Position, text, Some(1_700_000_000_000_000_000))
        else {
            unreachable!()
        };
        assert_eq!(
            placed.len(),
            2,
            "the boot epoch places FC boot stamps, never a companion clock or a bare number"
        );
        assert_eq!(placed[1].t_ms, 1_700_000_005_000);
        assert_eq!(placed[1].lon, None, "a null stays unknown");
    }

    #[test]
    fn channel_values_are_typed_and_unknown_words_stay_unknown() {
        let utc = "\"t\":{\"t_ns\":1000000,\"domain\":\"gps_utc\"}";
        let ChannelSeries::Gnss(gnss) = samples(
            ChannelName::Gnss,
            &format!(
                "{{{utc},\"v\":{{\"fix_type\":\"rtk_fixed\",\"satellites\":21}}}}\n{{{utc},\"v\":{{\"fix_type\":\"warp\",\"satellites\":1.5}}}}\n"
            ),
            None,
        ) else {
            unreachable!()
        };
        assert_eq!(gnss[0].fix, Some(GnssFix::RtkFixed));
        assert_eq!(gnss[0].satellites, Some(21));
        assert_eq!((gnss[1].fix, gnss[1].satellites), (None, None));

        let ChannelSeries::Attitude(attitude) = samples(
            ChannelName::Attitude,
            &format!("{{{utc},\"v\":{{\"q\":[1,0,0,0]}}}}\n{{{utc},\"v\":{{\"q\":[1,0,0]}}}}\n"),
            None,
        ) else {
            unreachable!()
        };
        assert_eq!(attitude[0].roll_rad, Some(0.0));
        assert_eq!(attitude[1].roll_rad, None);

        let ChannelSeries::Velocity(velocity) = samples(
            ChannelName::Velocity,
            &format!("{{{utc},\"v\":{{\"vn\":3,\"ve\":4}}}}\n{{{utc},\"v\":{{\"vn\":3}}}}\n"),
            None,
        ) else {
            unreachable!()
        };
        assert_eq!(velocity[0].ground_speed_m_s, Some(5.0));
        assert_eq!(velocity[1].ground_speed_m_s, None);
    }

    #[test]
    fn repeated_reaches_count_once_and_events_are_described() {
        let at = |ms: i64| {
            format!(
                "\"at\":{{\"t_ns\":{},\"domain\":\"gps_utc\"}}",
                ms * 1_000_000
            )
        };
        let text = [
            format!("{{{},\"name\":\"mission.item_reached\",\"detail\":{{\"seq\":1}}}}", at(3)),
            format!("{{{},\"name\":\"mission.item_reached\",\"detail\":{{\"seq\":1}}}}", at(4)),
            format!("{{{},\"name\":\"mission.item_reached\",\"detail\":{{\"seq\":2}}}}", at(5)),
            format!("{{{},\"name\":\"mission.item_reached\",\"detail\":{{\"seq\":1}}}}", at(6)),
            format!("{{{},\"name\":\"fc.mode_changed\",\"detail\":{{\"previous\":\"loiter\",\"current\":\"auto_mission\"}}}}", at(2)),
            format!("{{{},\"name\":\"fc.command_ack\",\"detail\":{{\"command_name\":\"ARM\",\"result\":\"DENIED\"}}}}", at(1)),
            format!("{{{},\"name\":\"fc.message\",\"detail\":{{\"text\":\"EKF ok\",\"severity\":6}}}}", at(7)),
            format!("{{{},\"name\":\"camera.trigger\",\"detail\":{{\"n\":2}}}}", at(8)),
            format!("{{{},\"name\":\"no.time\"}}", "\"at\":null"),
        ]
        .join("\n");
        let (events, reaches, mission) = read_events(text.as_bytes(), None).unwrap();
        assert_eq!(
            reaches.iter().map(|r| r.seq).collect::<Vec<_>>(),
            [1, 2, 1],
            "a DO_JUMP loop reaches seq 1 again"
        );
        assert!(mission);
        let labels: Vec<(&str, &str)> = events
            .iter()
            .map(|e| (e.label.as_str(), e.detail.as_str()))
            .collect();
        assert_eq!(
            labels,
            [
                ("ARM: DENIED", ""),
                ("loiter → auto_mission", ""),
                ("EKF ok", ""),
                ("camera.trigger", "{\"n\":2}"),
            ]
        );
        assert_eq!(events[0].error_code.as_deref(), Some("DENIED"));
        assert_eq!(events[2].severity, Some(6));
    }
}
