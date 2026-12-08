//! Sessions in process memory, backed by the `sessions` table.
//!
//! The cookie carries 32 random bytes as hex. The table and this cache key
//! on the SHA-256 of that value, so neither holds a usable credential. The
//! request path ([`Sessions::lookup`]) reads only memory; a cache miss reads
//! the table on a reader connection. Nothing on the request path waits for
//! the store writer.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, HeaderValue, header};
use sha2::{Digest, Sha256};
use simi_http::{Actor, BoxFuture, SESSION_COOKIE};
use tokio::sync::watch;

use crate::AccountRole;
use crate::clock::Clock;

/// A session unused this long ends. An open WebSocket counts as use.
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
    /// When the absolute lifetime runs out. Kept as a deadline rather than a
    /// login time, so a session read back after a restart gets only what it
    /// had left, whatever the machine's uptime.
    deadline: Instant,
    last_seen: Instant,
    /// Open WebSockets on this session. While one is open the session is in
    /// use, so the idle lifetime does not run.
    streams: u32,
    /// Never sent on. It is dropped with the slot, which wakes every open
    /// WebSocket of this session and no other.
    ended: watch::Sender<()>,
}

impl Live {
    fn new(user: SessionUser, deadline: Instant, now: Instant) -> Live {
        Live {
            user,
            deadline,
            last_seen: now,
            streams: 0,
            ended: watch::Sender::new(()),
        }
    }

    fn expired(&self, now: Instant) -> bool {
        now >= self.deadline || (self.streams == 0 && now.duration_since(self.last_seen) >= IDLE)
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
    Live(SessionUser),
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

type Slots = Mutex<HashMap<SessionKey, Slot>>;

/// Every path that ends a session removes or replaces its [`Slot::Live`],
/// and that alone closes the session's WebSockets.
#[derive(Default)]
pub(crate) struct Sessions {
    slots: Arc<Slots>,
    clock: Clock,
}

impl Sessions {
    pub(crate) fn new(clock: Clock) -> Sessions {
        Sessions {
            slots: Arc::default(),
            clock,
        }
    }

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
                Lookup::Live(live.user.clone())
            }
            Slot::Ended { .. } => Lookup::Ended,
        }
    }

    /// Caches a session just issued. Its row is already committed, so an
    /// admin may have revoked it already; that ending stands.
    pub(crate) fn insert_new(&self, key: SessionKey, user: SessionUser, now: Instant) {
        if let Entry::Vacant(vacant) = self.slots.lock().expect("sessions lock").entry(key) {
            vacant.insert(Slot::Live(Live::new(user, now + ABSOLUTE, now)));
        }
    }

    /// Caches a session read from the table on a miss, unless it expired or
    /// this process ended it while the read was in flight.
    pub(crate) fn admit(&self, key: SessionKey, stored: StoredSession, now: Instant) -> Lookup {
        let wall = unix_ms(self.clock.wall());
        let age = elapsed_ms(wall, stored.created_at_ms);
        let idle = elapsed_ms(wall, stored.last_seen_ms);
        let Some(left) = ABSOLUTE.checked_sub(age).filter(|left| !left.is_zero()) else {
            return Lookup::Ended;
        };
        if idle >= IDLE {
            return Lookup::Ended;
        }
        let mut slots = self.slots.lock().expect("sessions lock");
        match slots.entry(key) {
            Entry::Vacant(vacant) => {
                let user = stored.user.clone();
                vacant.insert(Slot::Live(Live::new(stored.user, now + left, now)));
                Lookup::Live(user)
            }
            Entry::Occupied(occupied) => match occupied.get() {
                Slot::Live(live) => Lookup::Live(live.user.clone()),
                Slot::Ended { .. } => Lookup::Ended,
            },
        }
    }

    /// Ends one session now and closes its WebSockets.
    pub(crate) fn end(&self, key: &SessionKey, now: Instant) {
        self.slots.lock().expect("sessions lock").insert(
            key.clone(),
            Slot::Ended {
                forget_at: now + ABSOLUTE,
            },
        );
    }

    /// Replaces the cached account of a live session with the table's.
    pub(crate) fn refresh(&self, key: &SessionKey, user: SessionUser) {
        if let Some(Slot::Live(live)) = self.slots.lock().expect("sessions lock").get_mut(key) {
            live.user = user;
        }
    }

    /// Every live session, with when it was last used. A session with an
    /// open WebSocket is in use now.
    pub(crate) fn live(&self, now: Instant) -> Vec<LiveEntry> {
        let wall = unix_ms(self.clock.wall());
        self.slots
            .lock()
            .expect("sessions lock")
            .iter()
            .filter_map(|(key, slot)| match slot {
                Slot::Live(live) => Some(LiveEntry {
                    key: key.clone(),
                    user: live.user.clone(),
                    last_seen_ms: if live.streams > 0 {
                        wall
                    } else {
                        wall.saturating_sub(as_ms(now.duration_since(live.last_seen)))
                    },
                }),
                Slot::Ended { .. } => None,
            })
            .collect()
    }

    /// Drops expired sessions, which closes their WebSockets, and tombstones
    /// that can no longer matter.
    pub(crate) fn sweep(&self, now: Instant) {
        self.slots
            .lock()
            .expect("sessions lock")
            .retain(|_, slot| match slot {
                Slot::Live(live) => !live.expired(now),
                Slot::Ended { forget_at } => now < *forget_at,
            });
    }

    /// Resolves when this session ends by logout, revocation, or a lifetime,
    /// and at once when it is not live now. Until the future is dropped the
    /// session counts as in use.
    pub(crate) fn ended(&self, key: &SessionKey, now: Instant) -> BoxFuture<'static, ()> {
        let mut slots = self.slots.lock().expect("sessions lock");
        let Some(Slot::Live(live)) = slots.get_mut(key) else {
            return Box::pin(std::future::ready(()));
        };
        if live.expired(now) {
            return Box::pin(std::future::ready(()));
        }
        live.streams += 1;
        let mut receiver = live.ended.subscribe();
        let open = OpenStream {
            slots: Arc::downgrade(&self.slots),
            key: key.clone(),
            clock: self.clock.clone(),
        };
        Box::pin(async move {
            let _open = open;
            let _ = receiver.changed().await;
        })
    }
}

/// One open WebSocket on a session. When it closes, the idle lifetime starts
/// again from that moment.
struct OpenStream {
    slots: Weak<Slots>,
    key: SessionKey,
    clock: Clock,
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        let Some(slots) = self.slots.upgrade() else {
            return;
        };
        let mut slots = slots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(Slot::Live(live)) = slots.get_mut(&self.key) {
            live.streams -= 1;
            live.last_seen = self.clock.now();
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
    use futures_util::FutureExt;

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

    #[test]
    fn a_session_revoked_before_login_caches_it_stays_ended() {
        let sessions = Sessions::default();
        let now = Instant::now();
        let key = Token::generate().key();
        sessions.end(&key, now);
        sessions.insert_new(key.clone(), user(), now);
        assert!(matches!(sessions.lookup(&key, now), Lookup::Ended));
        assert!(
            sessions.ended(&key, now).now_or_never().is_some(),
            "no WebSocket can open on it"
        );
    }

    #[test]
    fn a_session_read_back_keeps_only_the_lifetime_it_had_left() {
        let sessions = Sessions::default();
        let now = Instant::now();
        let wall = unix_ms(SystemTime::now());
        let key = Token::generate().key();
        let stored = StoredSession {
            user: user(),
            created_at_ms: wall - as_ms(ABSOLUTE - Duration::from_secs(60)),
            last_seen_ms: wall,
        };
        assert!(matches!(
            sessions.admit(key.clone(), stored, now),
            Lookup::Live(_)
        ));
        let soon = now + Duration::from_secs(61);
        assert!(matches!(sessions.lookup(&key, soon), Lookup::Ended));
    }

    #[test]
    fn an_open_stream_holds_off_the_idle_limit_but_not_the_absolute_one() {
        let sessions = Sessions::default();
        let start = Instant::now();
        let key = Token::generate().key();
        sessions.insert_new(key.clone(), user(), start);
        let mut ended = sessions.ended(&key, start);
        let watched_all_shift = start + IDLE + Duration::from_secs(3600);
        sessions.sweep(watched_all_shift);
        assert!(matches!(
            sessions.lookup(&key, watched_all_shift),
            Lookup::Live(_)
        ));
        assert!((&mut ended).now_or_never().is_none());
        sessions.sweep(start + ABSOLUTE);
        assert!(
            ended.now_or_never().is_some(),
            "the absolute lifetime closes the stream at the next sweep"
        );
    }

    #[test]
    fn the_idle_limit_runs_again_once_the_stream_closes() {
        let sessions = Sessions::default();
        let start = Instant::now();
        let key = Token::generate().key();
        sessions.insert_new(key.clone(), user(), start);
        drop(sessions.ended(&key, start));
        let closed = Instant::now();
        assert!(matches!(
            sessions.lookup(&key, closed + IDLE),
            Lookup::Ended
        ));
    }

    #[test]
    fn ending_one_session_wakes_only_its_streams() {
        let sessions = Sessions::default();
        let now = Instant::now();
        let laptop = Token::generate().key();
        let tablet = Token::generate().key();
        sessions.insert_new(laptop.clone(), user(), now);
        sessions.insert_new(tablet.clone(), user(), now);
        let laptop_stream = sessions.ended(&laptop, now);
        let mut tablet_stream = sessions.ended(&tablet, now);
        sessions.end(&laptop, now);
        assert!(laptop_stream.now_or_never().is_some());
        assert!((&mut tablet_stream).now_or_never().is_none());
        assert!(
            sessions.ended(&laptop, now).now_or_never().is_some(),
            "a session that is not live resolves at once"
        );
    }
}
