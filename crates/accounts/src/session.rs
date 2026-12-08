//! Sessions in process memory, backed by the `sessions` table.
//!
//! The cookie carries 32 random bytes as hex. The table and this cache key
//! on the SHA-256 of that value, so neither holds a usable credential. The
//! request path ([`Sessions::lookup`]) reads only memory; a cache miss reads
//! the table on a reader connection. Nothing on the request path waits for
//! the store writer.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, HeaderValue, header};
use sha2::{Digest, Sha256};
use simi_http::{Actor, BoxFuture, SESSION_COOKIE};
use tokio::sync::watch;

use crate::AccountRole;

/// A session unused this long ends.
pub(crate) const IDLE: Duration = Duration::from_secs(8 * 60 * 60);
/// A session ends this long after login however much it is used.
pub(crate) const ABSOLUTE: Duration = Duration::from_secs(24 * 60 * 60);

const TOKEN_BYTES: usize = 32;

/// The cookie value. Exists only between login and the `Set-Cookie` header,
/// and while a request carrying it is checked.
pub(crate) struct Token(String);

/// Hex SHA-256 of a [`Token`]: the `sessions.id_hash` column.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SessionKey(String);

impl Token {
    pub(crate) fn generate() -> Token {
        let mut bytes = [0u8; TOKEN_BYTES];
        getrandom::fill(&mut bytes).expect("the OS random source is available");
        Token(hex::encode(bytes))
    }

    /// The session cookie's value, or `None` when the request has none.
    pub(crate) fn from_headers(headers: &HeaderMap) -> Option<Token> {
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(name, _)| *name == SESSION_COOKIE)
            .map(|(_, value)| Token(value.to_owned()))
    }

    pub(crate) fn key(&self) -> SessionKey {
        SessionKey(hex::encode(Sha256::digest(self.0.as_bytes())))
    }

    /// `Path=/api` covers every domain's API and the app WebSocket. No
    /// `Max-Age`: the server enforces the lifetimes, and the browser drops
    /// the cookie when it closes.
    pub(crate) fn set_cookie(&self, secure: bool) -> HeaderValue {
        cookie(&self.0, secure, "")
    }

    pub(crate) fn clear_cookie(secure: bool) -> HeaderValue {
        cookie("", secure, "; Max-Age=0")
    }
}

fn cookie(value: &str, secure: bool, extra: &str) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::try_from(format!(
        "{SESSION_COOKIE}={value}; Path=/api; HttpOnly; SameSite=Strict{secure}{extra}"
    ))
    .expect("cookie is ASCII")
}

impl SessionKey {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_column(id_hash: String) -> SessionKey {
        SessionKey(id_hash)
    }
}

/// The account a session belongs to, as of the last time the table was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionUser {
    pub(crate) id: i64,
    pub(crate) username: String,
    pub(crate) role: AccountRole,
    pub(crate) must_change: bool,
}

impl SessionUser {
    pub(crate) fn actor(&self) -> Actor {
        Actor::User {
            id: self.id,
            username: self.username.clone(),
            role: self.role.into(),
        }
    }
}

/// A row of `sessions` joined with its user.
pub(crate) struct StoredSession {
    pub(crate) user: SessionUser,
    pub(crate) created_at_ms: i64,
    pub(crate) last_seen_ms: i64,
}

struct Live {
    user: SessionUser,
    issued: Instant,
    last_seen: Instant,
}

impl Live {
    fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.last_seen) >= IDLE || now.duration_since(self.issued) >= ABSOLUTE
    }
}

enum Slot {
    Live(Live),
    /// Ended in this process. Kept until it could no longer be valid, so a
    /// table read that started before the revocation committed cannot bring
    /// it back.
    Ended {
        forget_at: Instant,
    },
}

pub(crate) enum Lookup {
    Live(Actor),
    /// Revoked or past a lifetime.
    Ended,
    /// Not in memory; the table decides.
    Unknown,
}

/// What [`Sessions::live`] hands the resync: enough to check a session
/// against its row and to write back when it was last used.
pub(crate) struct LiveEntry {
    pub(crate) key: SessionKey,
    pub(crate) user: SessionUser,
    pub(crate) last_seen_ms: i64,
}

#[derive(Default)]
pub(crate) struct Sessions {
    slots: Mutex<HashMap<SessionKey, Slot>>,
    /// One channel per user. A send tells every open WebSocket of that user
    /// that a session of theirs ended.
    ended: Mutex<HashMap<i64, watch::Sender<()>>>,
}

impl Sessions {
    pub(crate) fn lookup(&self, key: &SessionKey, now: Instant) -> Lookup {
        let mut slots = self.slots.lock().expect("sessions lock");
        let Some(slot) = slots.get_mut(key) else {
            return Lookup::Unknown;
        };
        match slot {
            Slot::Live(live) if live.expired(now) => {
                slots.remove(key);
                Lookup::Ended
            }
            Slot::Live(live) => {
                live.last_seen = now;
                Lookup::Live(live.user.actor())
            }
            Slot::Ended { .. } => Lookup::Ended,
        }
    }

    /// Caches a session just issued. Its row is already committed.
    pub(crate) fn insert_new(&self, key: SessionKey, user: SessionUser, now: Instant) {
        self.slots.lock().expect("sessions lock").insert(
            key,
            Slot::Live(Live {
                user,
                issued: now,
                last_seen: now,
            }),
        );
    }

    /// Caches a session read from the table on a miss, unless it expired or
    /// this process ended it while the read was in flight.
    pub(crate) fn admit(&self, key: SessionKey, stored: StoredSession, now: Instant) -> Lookup {
        let wall = unix_ms(SystemTime::now());
        let age = elapsed_ms(wall, stored.created_at_ms);
        let idle = elapsed_ms(wall, stored.last_seen_ms);
        if age >= ABSOLUTE || idle >= IDLE {
            return Lookup::Ended;
        }
        let mut slots = self.slots.lock().expect("sessions lock");
        match slots.entry(key) {
            Entry::Vacant(vacant) => {
                let actor = stored.user.actor();
                vacant.insert(Slot::Live(Live {
                    user: stored.user,
                    issued: now.checked_sub(age).unwrap_or(now),
                    last_seen: now,
                }));
                Lookup::Live(actor)
            }
            Entry::Occupied(occupied) => match occupied.get() {
                Slot::Live(live) => Lookup::Live(live.user.actor()),
                Slot::Ended { .. } => Lookup::Ended,
            },
        }
    }

    /// Ends one session now and tells its user's WebSockets.
    pub(crate) fn end(&self, key: &SessionKey, now: Instant) {
        let user = {
            let mut slots = self.slots.lock().expect("sessions lock");
            let user = match slots.get(key) {
                Some(Slot::Live(live)) => Some(live.user.id),
                _ => None,
            };
            slots.insert(
                key.clone(),
                Slot::Ended {
                    forget_at: now + ABSOLUTE,
                },
            );
            user
        };
        if let Some(user) = user {
            self.notify(user);
        }
    }

    /// Replaces the cached account of a live session with the table's.
    pub(crate) fn refresh(&self, key: &SessionKey, user: SessionUser) {
        if let Some(Slot::Live(live)) = self.slots.lock().expect("sessions lock").get_mut(key) {
            live.user = user;
        }
    }

    /// Every live session, with when it was last used.
    pub(crate) fn live(&self, now: Instant) -> Vec<LiveEntry> {
        let wall = unix_ms(SystemTime::now());
        self.slots
            .lock()
            .expect("sessions lock")
            .iter()
            .filter_map(|(key, slot)| match slot {
                Slot::Live(live) => Some(LiveEntry {
                    key: key.clone(),
                    user: live.user.clone(),
                    last_seen_ms: wall.saturating_sub(as_ms(now.duration_since(live.last_seen))),
                }),
                Slot::Ended { .. } => None,
            })
            .collect()
    }

    /// Drops expired sessions and tombstones that can no longer matter.
    /// Expiry does not notify: the WebSocket check names a user, not a
    /// session, and one session timing out must not close the streams of
    /// another session of the same user.
    pub(crate) fn sweep(&self, now: Instant) {
        self.slots
            .lock()
            .expect("sessions lock")
            .retain(|_, slot| match slot {
                Slot::Live(live) => !live.expired(now),
                Slot::Ended { forget_at } => now < *forget_at,
            });
    }

    /// Resolves when a session of `user` is ended by logout or by a
    /// revocation found in the table. Resolves at once when the user holds
    /// no live session, which covers an end that landed before this call.
    pub(crate) fn ended(&self, user: i64) -> BoxFuture<'static, ()> {
        let mut receiver = self
            .ended
            .lock()
            .expect("ended lock")
            .entry(user)
            .or_insert_with(|| watch::Sender::new(()))
            .subscribe();
        if !self.holds_live(user) {
            return Box::pin(std::future::ready(()));
        }
        Box::pin(async move {
            let _ = receiver.changed().await;
        })
    }

    fn holds_live(&self, user: i64) -> bool {
        self.slots
            .lock()
            .expect("sessions lock")
            .values()
            .any(|slot| matches!(slot, Slot::Live(live) if live.user.id == user))
    }

    fn notify(&self, user: i64) {
        if let Some(sender) = self.ended.lock().expect("ended lock").get(&user) {
            sender.send_replace(());
        }
    }
}

pub(crate) fn unix_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, as_ms)
}

fn as_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn elapsed_ms(now_ms: i64, then_ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(now_ms.saturating_sub(then_ms)).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(cookie: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, cookie.parse().unwrap());
        headers
    }

    #[test]
    fn cookie_value_is_found_among_others() {
        let token = Token::from_headers(&headers("theme=dark; simi_session=abc123; x=1")).unwrap();
        assert_eq!(token.0, "abc123");
        assert!(Token::from_headers(&headers("simi_sessionx=abc")).is_none());
        assert!(Token::from_headers(&HeaderMap::new()).is_none());
    }

    #[test]
    fn cookie_attributes() {
        let token = Token("t".to_owned());
        assert_eq!(
            token.set_cookie(false),
            "simi_session=t; Path=/api; HttpOnly; SameSite=Strict"
        );
        assert_eq!(
            token.set_cookie(true),
            "simi_session=t; Path=/api; HttpOnly; SameSite=Strict; Secure"
        );
        assert_eq!(
            Token::clear_cookie(false),
            "simi_session=; Path=/api; HttpOnly; SameSite=Strict; Max-Age=0"
        );
    }

    fn user() -> SessionUser {
        SessionUser {
            id: 1,
            username: "admin".to_owned(),
            role: AccountRole::Admin,
            must_change: false,
        }
    }

    #[test]
    fn idle_and_absolute_lifetimes_end_a_session() {
        let sessions = Sessions::default();
        let start = Instant::now();
        let key = Token::generate().key();
        sessions.insert_new(key.clone(), user(), start);
        let mut now = start;
        while now.duration_since(start) < ABSOLUTE - Duration::from_secs(3600) {
            now += IDLE - Duration::from_secs(60);
            assert!(matches!(sessions.lookup(&key, now), Lookup::Live(_)));
        }
        let past_absolute = start + ABSOLUTE;
        assert!(matches!(
            sessions.lookup(&key, past_absolute),
            Lookup::Ended
        ));

        let idle_key = Token::generate().key();
        sessions.insert_new(idle_key.clone(), user(), start);
        assert!(matches!(
            sessions.lookup(&idle_key, start + IDLE),
            Lookup::Ended
        ));
    }

    #[test]
    fn a_read_in_flight_cannot_revive_an_ended_session() {
        let sessions = Sessions::default();
        let now = Instant::now();
        let key = Token::generate().key();
        sessions.insert_new(key.clone(), user(), now);
        sessions.end(&key, now);
        let wall = unix_ms(SystemTime::now());
        let stale_read = StoredSession {
            user: user(),
            created_at_ms: wall,
            last_seen_ms: wall,
        };
        assert!(matches!(
            sessions.admit(key.clone(), stale_read, now),
            Lookup::Ended
        ));
        assert!(matches!(sessions.lookup(&key, now), Lookup::Ended));
    }
}
