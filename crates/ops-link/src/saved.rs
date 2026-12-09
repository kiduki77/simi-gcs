//! What the link area keeps in the database: the links an operator added, the stream rate of each
//! group, and every vehicle's signing replay floors. Rows become typed values here and
//! nowhere else.

use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ops_api::{
    Baud, Host, LinkEndpoint, LinkOrigin, LinkRole, SerialDevice, SigningFloors, SigningSave,
    SigningStream, SigningTimestampStore, SigningTimestampsUnreadable, Sysid,
};
use serde::{Deserialize, Serialize};
use simi_store::rusqlite::types::Type;
use simi_store::rusqlite::{self, Row, Transaction};
use simi_store::{Durability, MigrationSet, Store, StoreError};

use crate::stream::{StreamGroup, StreamRate, StreamRates};

/// The `links`, `stream_rates`, `signing_floors` and `beacon_floors` tables.
pub const MIGRATIONS: MigrationSet = simi_store::migrations!(
    "ops_link",
    [
        "0001_links",
        "0002_stream_rates",
        "0003_signing_timestamps",
        "0004_signing_floors"
    ]
);

/// A `links` row id. Stable across restarts, unlike the [`ops_api::LinkId`] a run gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SavedLinkId(i64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedLink {
    pub id: SavedLinkId,
    pub endpoint: LinkEndpoint,
    pub role: LinkRole,
    pub origin: LinkOrigin,
    pub created_by: String,
    pub created_at: SystemTime,
}

/// Cheap to clone. The store must have [`MIGRATIONS`] applied.
#[derive(Clone)]
pub struct LinkStore {
    store: Store,
}

impl LinkStore {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// In the order they were added. A row that does not read back as a link is left out with a
    /// warning, so one bad row never keeps the others from starting.
    pub async fn links(&self) -> Result<Vec<SavedLink>, StoreError> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT id, origin, endpoint_json, role, created_by, created_at
                     FROM links ORDER BY id",
                )?;
                let rows = statement.query_map([], |row| Ok((row.get(0)?, saved_link(row))))?;
                let mut links = Vec::new();
                for row in rows {
                    let (id, link): (i64, _) = row?;
                    match link {
                        Ok(link) => links.push(link),
                        Err(error) => {
                            tracing::warn!(id, %error, "saved link unreadable, not started");
                        }
                    }
                }
                Ok(links)
            })
            .await
    }

    /// Saves a link before it is reported added, so a power cut never forgets one the operator
    /// saw added, and runs `also` in the same transaction. A discovered or sim link has no row:
    /// the first lives as long as its beacons, the second as long as its Studio attachment.
    pub async fn insert<F>(
        &self,
        endpoint: &LinkEndpoint,
        role: LinkRole,
        origin: LinkOrigin,
        created_by: &str,
        also: F,
    ) -> Result<SavedLinkId, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> rusqlite::Result<()> + Send + 'static,
    {
        let origin = origin_column(origin).ok_or(StoreError::Constraint {
            kind: simi_store::ConstraintKind::Check,
            message: "a discovered or sim link is never saved".to_owned(),
        })?;
        let row = (
            origin,
            endpoint_json(endpoint),
            role_column(role),
            created_by.to_owned(),
            unix_ms(SystemTime::now()),
        );
        self.store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "INSERT INTO links (origin, endpoint_json, role, created_by, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    row,
                )?;
                let id = SavedLinkId(tx.last_insert_rowid());
                also(tx)?;
                Ok(id)
            })
            .await
    }

    /// Deletes the row and runs `also` in the same transaction, so a record of the removal
    /// commits or rolls back with it.
    pub async fn delete<F>(&self, id: SavedLinkId, also: F) -> Result<(), StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> rusqlite::Result<()> + Send + 'static,
    {
        self.store
            .write(Durability::Critical, move |tx| {
                tx.execute("DELETE FROM links WHERE id = ?1", [id.0])?;
                also(tx)?;
                Ok(())
            })
            .await
    }

    pub async fn stream_rates(&self) -> Result<StreamRates, StoreError> {
        self.store
            .read(|conn| {
                let mut rates = StreamRates::DEFAULT;
                let mut statement = conn.prepare(r#"SELECT "group", hz FROM stream_rates"#)?;
                let mut rows = statement.query([])?;
                while let Some(row) = rows.next()? {
                    let group: String = row.get(0)?;
                    let hz: i64 = row.get(1)?;
                    let rate = u8::try_from(hz)
                        .ok()
                        .and_then(StreamRate::new)
                        .ok_or_else(|| bad_column(1, &hz.to_string()))?;
                    match group_of(&group).ok_or_else(|| bad_column(0, &group))? {
                        StreamGroup::Radio => rates.radio = rate,
                        StreamGroup::Ip => rates.ip = rate,
                    }
                }
                Ok(rates)
            })
            .await
    }

    /// Runs `also` in the transaction that saves the rates.
    pub async fn set_stream_rates<F>(&self, rates: StreamRates, also: F) -> Result<(), StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> rusqlite::Result<()> + Send + 'static,
    {
        self.store
            .write(Durability::Critical, move |tx| {
                for group in StreamGroup::ALL {
                    tx.execute(
                        r#"INSERT INTO stream_rates ("group", hz) VALUES (?1, ?2)
                           ON CONFLICT ("group") DO UPDATE SET hz = excluded.hz"#,
                        (group_column(group), rates.get(group).hz()),
                    )?;
                }
                also(tx)?;
                Ok(())
            })
            .await
    }

    /// Every vehicle's signing floors. The link manager must not start when this fails: it
    /// would accept frames recorded before the restart.
    pub async fn load_signing_floors(&self) -> Result<SigningFloors, SigningTimestampsUnreadable> {
        let loaded = self
            .store
            .read(|conn| {
                let mut statement = conn
                    .prepare("SELECT link_id, system, component, timestamp FROM signing_floors")?;
                let streams = statement
                    .query_map([], |row| {
                        let stream = SigningStream {
                            link_id: row.get(0)?,
                            system: row.get(1)?,
                            component: row.get(2)?,
                        };
                        let timestamp: i64 = row.get(3)?;
                        Ok((stream, timestamp.cast_unsigned()))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                let mut statement = conn.prepare("SELECT sysid, timestamp FROM beacon_floors")?;
                let beacons = statement
                    .query_map([], |row| {
                        let sysid: u8 = row.get(0)?;
                        let timestamp: i64 = row.get(1)?;
                        let sysid = Sysid::new(sysid).ok_or_else(|| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0,
                                Type::Integer,
                                "sysid out of range".into(),
                            )
                        })?;
                        Ok((sysid, timestamp.cast_unsigned()))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                Ok::<_, StoreError>(SigningFloors { streams, beacons })
            })
            .await;
        loaded.map_err(|error| {
            tracing::error!(%error, "signing floors not loaded");
            SigningTimestampsUnreadable
        })
    }

    async fn save_floors(
        &self,
        floors: SigningFloors,
        durability: Durability,
    ) -> Result<(), StoreError> {
        self.store
            .write(durability, move |tx| {
                // Never moves a stored floor back.
                for (stream, timestamp) in floors.streams {
                    tx.execute(
                        "INSERT INTO signing_floors (link_id, system, component, timestamp)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (link_id, system, component)
                         DO UPDATE SET timestamp = max(timestamp, excluded.timestamp)",
                        (
                            stream.link_id,
                            stream.system,
                            stream.component,
                            timestamp.cast_signed(),
                        ),
                    )?;
                }
                for (sysid, timestamp) in floors.beacons {
                    tx.execute(
                        "INSERT INTO beacon_floors (sysid, timestamp) VALUES (?1, ?2)
                         ON CONFLICT (sysid)
                         DO UPDATE SET timestamp = max(timestamp, excluded.timestamp)",
                        (sysid.get(), timestamp.cast_signed()),
                    )?;
                }
                Ok(())
            })
            .await
    }
}

/// The link manager calls this on the blocking pool, so it may wait for the database.
impl SigningTimestampStore for LinkStore {
    fn save(&self, floors: &SigningFloors, how: SigningSave) {
        let durability = match how {
            SigningSave::Periodic => Durability::Normal,
            SigningSave::Durable => Durability::Critical,
        };
        let saved = tokio::runtime::Handle::current()
            .block_on(self.save_floors(floors.clone(), durability));
        if let Err(error) = saved {
            tracing::error!(%error, "signing floors not saved");
        }
    }
}

/// The `endpoint_json` column. Equal endpoints give equal text.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
enum EndpointRow {
    Serial { device: String, baud: u32 },
    UdpListen { bind: SocketAddr },
    UdpClient { host: String, port: u16 },
    TcpClient { host: String, port: u16 },
}

fn endpoint_json(endpoint: &LinkEndpoint) -> String {
    let row = match endpoint {
        LinkEndpoint::Serial { device, baud } => EndpointRow::Serial {
            device: device.as_str().to_owned(),
            baud: baud.get(),
        },
        LinkEndpoint::UdpListen { bind } => EndpointRow::UdpListen { bind: *bind },
        LinkEndpoint::UdpClient { host, port } => EndpointRow::UdpClient {
            host: host.as_str().to_owned(),
            port: port.get(),
        },
        LinkEndpoint::TcpClient { host, port } => EndpointRow::TcpClient {
            host: host.as_str().to_owned(),
            port: port.get(),
        },
    };
    serde_json::to_string(&row).expect("an endpoint row serializes")
}

fn endpoint_of(text: &str) -> Option<LinkEndpoint> {
    Some(match serde_json::from_str(text).ok()? {
        EndpointRow::Serial { device, baud } => LinkEndpoint::Serial {
            device: SerialDevice::new(&device)?,
            baud: Baud::new(baud)?,
        },
        EndpointRow::UdpListen { bind } => LinkEndpoint::UdpListen { bind },
        EndpointRow::UdpClient { host, port } => LinkEndpoint::UdpClient {
            host: Host::new(&host)?,
            port: NonZeroU16::new(port)?,
        },
        EndpointRow::TcpClient { host, port } => LinkEndpoint::TcpClient {
            host: Host::new(&host)?,
            port: NonZeroU16::new(port)?,
        },
    })
}

fn saved_link(row: &Row<'_>) -> rusqlite::Result<SavedLink> {
    let origin: String = row.get(1)?;
    let endpoint: String = row.get(2)?;
    let role: String = row.get(3)?;
    let created_at: i64 = row.get(5)?;
    Ok(SavedLink {
        id: SavedLinkId(row.get(0)?),
        origin: origin_of(&origin).ok_or_else(|| bad_column(1, &origin))?,
        endpoint: endpoint_of(&endpoint).ok_or_else(|| bad_column(2, &endpoint))?,
        role: role_of(&role).ok_or_else(|| bad_column(3, &role))?,
        created_by: row.get(4)?,
        created_at: UNIX_EPOCH + Duration::from_millis(created_at.cast_unsigned()),
    })
}

fn bad_column(column: usize, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        Type::Text,
        format!("unexpected value {value:?}").into(),
    )
}

fn unix_ms(at: SystemTime) -> i64 {
    let ms = at
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(ms).unwrap_or(i64::MAX)
}

const ORIGINS: [(LinkOrigin, &str); 3] = [
    (LinkOrigin::Fixed, "fixed"),
    (LinkOrigin::Manual, "manual"),
    (LinkOrigin::Registry, "registry"),
];

fn origin_column(origin: LinkOrigin) -> Option<&'static str> {
    ORIGINS
        .iter()
        .find(|(known, _)| *known == origin)
        .map(|(_, column)| *column)
}

fn origin_of(column: &str) -> Option<LinkOrigin> {
    ORIGINS
        .iter()
        .find(|(_, known)| *known == column)
        .map(|(origin, _)| *origin)
}

const ROLES: [(LinkRole, &str); 3] = [
    (LinkRole::Primary, "primary"),
    (LinkRole::Secondary, "secondary"),
    (LinkRole::Recovery, "recovery"),
];

fn role_column(role: LinkRole) -> &'static str {
    ROLES
        .iter()
        .find(|(known, _)| *known == role)
        .map(|(_, column)| *column)
        .expect("every role has a column value")
}

fn role_of(column: &str) -> Option<LinkRole> {
    ROLES
        .iter()
        .find(|(_, known)| *known == column)
        .map(|(role, _)| *role)
}

fn group_column(group: StreamGroup) -> &'static str {
    match group {
        StreamGroup::Radio => "radio",
        StreamGroup::Ip => "ip",
    }
}

fn group_of(column: &str) -> Option<StreamGroup> {
    StreamGroup::ALL
        .into_iter()
        .find(|group| group_column(*group) == column)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_endpoint_reads_back_from_its_column() {
        let endpoints = [
            LinkEndpoint::Serial {
                device: SerialDevice::new("COM3").unwrap(),
                baud: Baud::new(57_600).unwrap(),
            },
            LinkEndpoint::UdpListen {
                bind: "0.0.0.0:14600".parse().unwrap(),
            },
            LinkEndpoint::UdpClient {
                host: Host::new("192.168.1.20").unwrap(),
                port: NonZeroU16::new(14550).unwrap(),
            },
            LinkEndpoint::TcpClient {
                host: Host::new("localhost").unwrap(),
                port: NonZeroU16::new(5760).unwrap(),
            },
        ];
        for endpoint in endpoints {
            let column = endpoint_json(&endpoint);
            assert_eq!(endpoint_of(&column), Some(endpoint), "{column}");
        }
        assert_eq!(
            endpoint_of(r#"{"transport":"tcp_client","host":"","port":5760}"#),
            None
        );
    }
}
