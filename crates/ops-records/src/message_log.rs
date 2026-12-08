//! STATUSTEXT lines: chunks joined into one line, kept per vehicle in `message_log`.

use std::collections::HashMap;
use std::num::NonZeroU16;
use std::time::Instant;

use axum::Json;
use axum::extract::{Path, Query, State};
use ops_api::{Stamp, Sysid};
use serde::{Deserialize, Serialize};
use simi_store::rusqlite::{self, Connection, Transaction, params};
use simi_store::{Store, StoreError};
use utoipa::{IntoParams, ToSchema};

use crate::{RecordsError, mono_us, page_limit, unix_ms};

/// MAVLink puts at most this many bytes of text in one STATUSTEXT. A chunk that fills the field
/// may continue in the next one.
pub const TEXT_FIELD: usize = 50;

const AUTOPILOT_COMPONENT: u8 = 1;
const CAMERA_COMPONENT: u8 = 100;

/// MAV_SEVERITY.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Emergency = 0,
    Alert = 1,
    Critical = 2,
    Error = 3,
    Warning = 4,
    Notice = 5,
    Info = 6,
    Debug = 7,
}

impl Severity {
    pub const fn from_mavlink(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Emergency,
            1 => Self::Alert,
            2 => Self::Critical,
            3 => Self::Error,
            4 => Self::Warning,
            5 => Self::Notice,
            6 => Self::Info,
            7 => Self::Debug,
            _ => return None,
        })
    }
}

/// One STATUSTEXT as it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusText {
    pub sysid: Sysid,
    pub component: u8,
    pub severity: Severity,
    /// The text field as sent: NUL padded when shorter than the field.
    pub text: [u8; TEXT_FIELD],
    /// MAVLink 2 `id`. The chunks of one long text share it; `None` (0 on the wire) is a text
    /// that stands alone.
    pub chunk_id: Option<NonZeroU16>,
    pub at: Stamp,
}

/// A whole line, ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    sysid: Sysid,
    component: u8,
    severity: Severity,
    text: String,
    at: Stamp,
}

struct Pending {
    chunk_id: NonZeroU16,
    severity: Severity,
    bytes: Vec<u8>,
    at: Stamp,
}

/// Joins chunked STATUSTEXT into lines. A chunk that does not fill the field ends its line. A text
/// from the same component with another id, or with none, ends the line in progress first, so a
/// lost last chunk costs only the wait for the next text.
#[derive(Default)]
pub(crate) struct Joiner {
    pending: HashMap<(Sysid, u8), Pending>,
}

impl Joiner {
    pub(crate) fn push(&mut self, status: &StatusText, lines: &mut Vec<Line>) {
        if !shown(status.component, status.severity) {
            return;
        }
        let key = (status.sysid, status.component);
        let length = status
            .text
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(TEXT_FIELD);
        let bytes = &status.text[..length];
        if let Some(pending) = self.pending.remove(&key) {
            if Some(pending.chunk_id) == status.chunk_id {
                self.continue_line(key, pending, bytes, status.at, lines);
                return;
            }
            lines.push(line(key, pending.severity, &pending.bytes, pending.at));
        }
        match status.chunk_id {
            None => lines.push(line(key, status.severity, bytes, status.at)),
            Some(chunk_id) => {
                let pending = Pending {
                    chunk_id,
                    severity: status.severity,
                    bytes: Vec::new(),
                    at: status.at,
                };
                self.continue_line(key, pending, bytes, status.at, lines);
            }
        }
    }

    fn continue_line(
        &mut self,
        key: (Sysid, u8),
        mut pending: Pending,
        bytes: &[u8],
        at: Stamp,
        lines: &mut Vec<Line>,
    ) {
        pending.bytes.extend_from_slice(bytes);
        pending.at = at;
        if bytes.len() == TEXT_FIELD {
            self.pending.insert(key, pending);
        } else {
            lines.push(line(key, pending.severity, &pending.bytes, pending.at));
        }
    }

    /// Ends every line in progress, for shutdown.
    pub(crate) fn finish(&mut self, lines: &mut Vec<Line>) {
        for (key, pending) in self.pending.drain() {
            lines.push(line(key, pending.severity, &pending.bytes, pending.at));
        }
    }
}

/// The old GCS showed the autopilot's texts and the camera's warnings; the gimbal and the camera
/// otherwise chatter.
fn shown(component: u8, severity: Severity) -> bool {
    component == AUTOPILOT_COMPONENT
        || (component == CAMERA_COMPONENT && severity <= Severity::Warning)
}

fn line((sysid, component): (Sysid, u8), severity: Severity, bytes: &[u8], at: Stamp) -> Line {
    Line {
        sysid,
        component,
        severity,
        text: String::from_utf8_lossy(bytes).trim_end().to_owned(),
        at,
    }
}

pub(crate) fn insert(tx: &Transaction<'_>, epoch: Instant, lines: &[Line]) -> rusqlite::Result<()> {
    let mut statement = tx.prepare_cached(
        "INSERT INTO message_log (sysid, component, severity, text, at_wall, at_mono) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for line in lines {
        statement.execute(params![
            line.sysid.get(),
            line.component,
            line.severity as u8,
            line.text,
            unix_ms(line.at.wall),
            mono_us(epoch, line.at.mono),
        ])?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct VehicleMessage {
    pub id: i64,
    pub sysid: u8,
    pub component: u8,
    pub severity: Severity,
    pub text: String,
    /// Unix milliseconds when the last chunk arrived.
    pub at_wall: i64,
    /// Microseconds on the recorder's monotonic clock.
    pub at_mono: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MessagePage {
    /// Newest first.
    pub messages: Vec<VehicleMessage>,
    /// Pass as `before` for the next older page. `None` when this page is the last.
    pub next_before: Option<i64>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct MessageQuery {
    /// Only lines older than this id.
    before: Option<i64>,
    /// 1 to 500. Default 50.
    limit: Option<u32>,
}

/// A vehicle's STATUSTEXT lines, newest first.
#[utoipa::path(get, path = "/vehicles/{sysid}/messages",
    params(("sysid" = u8, Path), MessageQuery),
    responses((status = 200, body = MessagePage)))]
pub(crate) async fn list_messages(
    State(store): State<Store>,
    Path(sysid): Path<u8>,
    Query(query): Query<MessageQuery>,
) -> Result<Json<MessagePage>, RecordsError> {
    let sysid = Sysid::new(sysid).ok_or(RecordsError::UnknownVehicle)?;
    let limit = page_limit(query.limit);
    let messages = store
        .read(move |conn| select(conn, sysid, query.before, limit))
        .await?;
    let next_before = (messages.len() == limit as usize)
        .then(|| messages.last().map(|message| message.id))
        .flatten();
    Ok(Json(MessagePage {
        messages,
        next_before,
    }))
}

fn select(
    conn: &Connection,
    sysid: Sysid,
    before: Option<i64>,
    limit: u32,
) -> Result<Vec<VehicleMessage>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, sysid, component, severity, text, at_wall, at_mono FROM message_log \
         WHERE sysid = ?1 AND (?2 IS NULL OR id < ?2) ORDER BY id DESC LIMIT ?3",
    )?;
    let rows = statement
        .query_map(params![sysid.get(), before, limit], |row| {
            let severity: u8 = row.get(3)?;
            Ok(VehicleMessage {
                id: row.get(0)?,
                sysid: row.get(1)?,
                component: row.get(2)?,
                severity: Severity::from_mavlink(severity).ok_or_else(|| {
                    rusqlite::Error::IntegralValueOutOfRange(3, i64::from(severity))
                })?,
                text: row.get(4)?,
                at_wall: row.get(5)?,
                at_mono: row.get(6)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(text: &str, chunk_id: u16) -> StatusText {
        let mut field = [0u8; TEXT_FIELD];
        field[..text.len()].copy_from_slice(text.as_bytes());
        StatusText {
            sysid: Sysid::new(1).unwrap(),
            component: AUTOPILOT_COMPONENT,
            severity: Severity::Error,
            text: field,
            chunk_id: NonZeroU16::new(chunk_id),
            at: Stamp::now(),
        }
    }

    fn texts(inputs: Vec<StatusText>) -> Vec<String> {
        let mut joiner = Joiner::default();
        let mut lines = Vec::new();
        for input in inputs {
            joiner.push(&input, &mut lines);
        }
        lines.into_iter().map(|line| line.text).collect()
    }

    #[test]
    fn a_short_chunk_is_a_whole_line() {
        assert_eq!(texts(vec![status("short message", 7)]), ["short message"]);
    }

    #[test]
    fn another_id_or_a_plain_text_ends_the_line_in_progress() {
        let full = "x".repeat(TEXT_FIELD);
        assert_eq!(
            texts(vec![status(&full, 1), status("next", 2)]),
            [full.as_str(), "next"]
        );
        assert_eq!(
            texts(vec![status(&full, 1), status("plain", 0)]),
            [full.as_str(), "plain"]
        );
    }

    #[test]
    fn trailing_whitespace_is_trimmed() {
        let full = "x".repeat(TEXT_FIELD);
        assert_eq!(
            texts(vec![status(&full, 9), status("end\t ", 9)]),
            [format!("{full}end")]
        );
    }

    #[test]
    fn a_character_split_across_chunks_survives() {
        let ga = "가".as_bytes();
        let mut split = status(&"x".repeat(TEXT_FIELD - 1), 5);
        split.text[TEXT_FIELD - 1] = ga[0];
        let mut tail = status("", 5);
        tail.text[..2].copy_from_slice(&ga[1..]);
        assert_eq!(
            texts(vec![split, tail]),
            [format!("{}가", "x".repeat(TEXT_FIELD - 1))]
        );
    }
}
