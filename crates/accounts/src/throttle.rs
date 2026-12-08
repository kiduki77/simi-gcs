//! Login attempt limits, kept in process memory.
//!
//! Three counts, each forgotten after an hour without failures:
//!
//! - Per username and client address: 5 free failures, then a lock of 2 s
//!   doubling to 300 s. This is the lock that refuses a guess. Keying it on
//!   the address as well means a host on the LAN cannot lock someone else
//!   out by failing on their username.
//! - Per client address over all usernames: 20 free failures, then 2 s
//!   doubling to 900 s, against one host spraying many usernames.
//! - Per username over all addresses: past 50 failures an address gets no
//!   free failures for that username, so every failure locks it. An address
//!   with no failures is never refused, so the owner still logs in.
//!
//! Signups count per client address too: 6 admitted, then 30 s doubling to an
//! hour. Every signup counts, since a signup never fails visibly.
//!
//! An attempt counts as a failure the moment it is admitted, under the same
//! lock as the check, before any hashing. A success takes its count back.
//! So however many attempts arrive at once, no more are evaluated than the
//! limits allow. All counts of a username start over when its stored
//! password hash changes, such as after a reset.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

const FORGET_AFTER: Duration = Duration::from_secs(3600);

struct Backoff {
    free_failures: u32,
    base_lock: Duration,
    max_lock: Duration,
}

const PAIR: Backoff = Backoff {
    free_failures: 5,
    base_lock: Duration::from_secs(2),
    max_lock: Duration::from_secs(300),
};

// A control room logs in many people from one address, so it gets more free
// failures. Only that address is locked, so the cap can be longer.
const ADDRESS: Backoff = Backoff {
    free_failures: 20,
    base_lock: Duration::from_secs(2),
    max_lock: Duration::from_secs(900),
};

const SIGNUP: Backoff = Backoff {
    free_failures: 5,
    base_lock: Duration::from_secs(30),
    max_lock: Duration::from_secs(3600),
};

/// Failures on one username, over all addresses, past which a pair has no
/// free failures left.
const USER_CAP: u32 = 50;

impl Backoff {
    fn lock(&self, failures: u32, free_failures: u32) -> Duration {
        let over = failures.saturating_sub(free_failures);
        if over == 0 {
            return Duration::ZERO;
        }
        (self.base_lock * (1 << (over - 1).min(16))).min(self.max_lock)
    }
}

/// The address a client is counted under. IPv4-mapped IPv6 counts as the
/// IPv4 address, and IPv6 as its /64, since one host can take any address
/// in its /64.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ClientNet(IpAddr);

impl ClientNet {
    pub(crate) fn of(address: IpAddr) -> ClientNet {
        ClientNet(match address {
            IpAddr::V4(v4) => IpAddr::V4(v4),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
            },
        })
    }
}

#[derive(Clone, Copy)]
struct Count {
    failures: u32,
    last_failure: Instant,
}

impl Count {
    fn new(now: Instant) -> Count {
        Count {
            failures: 0,
            last_failure: now,
        }
    }

    fn forgotten(&self, now: Instant) -> bool {
        now.duration_since(self.last_failure) > FORGET_AFTER
    }

    fn current(&mut self, now: Instant) -> &mut Count {
        if self.forgotten(now) {
            self.failures = 0;
        }
        self
    }

    fn retry_after(&self, backoff: &Backoff, free_failures: u32, now: Instant) -> Duration {
        (self.last_failure + backoff.lock(self.failures, free_failures))
            .saturating_duration_since(now)
    }

    fn add(&mut self, now: Instant) {
        self.failures += 1;
        self.last_failure = now;
    }

    /// Takes back one admitted attempt that succeeded. `last_failure` stays,
    /// so a lock can only last longer than it would have, never shorter.
    fn take_back(&mut self) {
        self.failures = self.failures.saturating_sub(1);
    }
}

struct UserCounts {
    /// Fingerprint of the stored password hash these counts were made
    /// against, `None` for a username with no account.
    password: Option<u64>,
    all: Count,
    by_address: HashMap<ClientNet, Count>,
}

/// An admitted login attempt, already counted as a failure.
pub(crate) struct Attempt {
    username: String,
    net: ClientNet,
}

pub(crate) struct LoginThrottle {
    users: HashMap<String, UserCounts>,
    addresses: HashMap<ClientNet, Count>,
    signups: HashMap<ClientNet, Count>,
}

impl LoginThrottle {
    pub(crate) fn new() -> Self {
        LoginThrottle {
            users: HashMap::new(),
            addresses: HashMap::new(),
            signups: HashMap::new(),
        }
    }

    /// Admits an attempt and counts it as a failure, or refuses it with the
    /// whole seconds to wait, rounded up. `stored_hash` is the account's
    /// password hash as just read, `None` when the username has no account.
    pub(crate) fn begin(
        &mut self,
        username: &str,
        net: ClientNet,
        stored_hash: Option<&str>,
        now: Instant,
    ) -> Result<Attempt, u64> {
        let username = username.to_lowercase();
        let password = stored_hash.map(fingerprint);
        let user = self
            .users
            .entry(username.clone())
            .or_insert_with(|| UserCounts {
                password,
                all: Count::new(now),
                by_address: HashMap::new(),
            });
        if user.password != password {
            *user = UserCounts {
                password,
                all: Count::new(now),
                by_address: HashMap::new(),
            };
        }
        let all = user.all.current(now);
        let pair_free = if all.failures >= USER_CAP {
            0
        } else {
            PAIR.free_failures
        };
        let pair = user
            .by_address
            .entry(net)
            .or_insert_with(|| Count::new(now))
            .current(now);
        let address = self
            .addresses
            .entry(net)
            .or_insert_with(|| Count::new(now))
            .current(now);
        let wait = pair
            .retry_after(&PAIR, pair_free, now)
            .max(address.retry_after(&ADDRESS, ADDRESS.free_failures, now));
        if !wait.is_zero() {
            return Err(whole_seconds(wait));
        }
        pair.add(now);
        address.add(now);
        all.add(now);
        let pair_lock = PAIR.lock(pair.failures, pair_free);
        let address_lock = ADDRESS.lock(address.failures, ADDRESS.free_failures);
        if !pair_lock.is_zero() || !address_lock.is_zero() {
            tracing::warn!(
                %username,
                address = %net.0,
                pair_failures = pair.failures,
                address_failures = address.failures,
                user_failures = all.failures,
                lock_s = pair_lock.max(address_lock).as_secs(),
                "login lock engaged"
            );
        }
        Ok(Attempt { username, net })
    }

    /// Admits and counts a signup from `net`, or refuses it with the whole
    /// seconds to wait.
    pub(crate) fn begin_signup(&mut self, net: ClientNet, now: Instant) -> Result<(), u64> {
        let count = self
            .signups
            .entry(net)
            .or_insert_with(|| Count::new(now))
            .current(now);
        let wait = count.retry_after(&SIGNUP, SIGNUP.free_failures, now);
        if !wait.is_zero() {
            return Err(whole_seconds(wait));
        }
        count.add(now);
        Ok(())
    }

    /// The attempt's password was right. Its username and address start
    /// over; the address-wide and username-wide counts take it back.
    pub(crate) fn succeeded(&mut self, attempt: &Attempt) {
        if let Some(user) = self.users.get_mut(&attempt.username) {
            user.by_address.remove(&attempt.net);
            user.all.take_back();
        }
        if let Some(address) = self.addresses.get_mut(&attempt.net) {
            address.take_back();
        }
    }

    /// Drops counts old enough to be forgotten, so many distinct usernames
    /// cannot grow the tables without bound.
    pub(crate) fn prune(&mut self, now: Instant) {
        self.addresses.retain(|_, count| !count.forgotten(now));
        self.signups.retain(|_, count| !count.forgotten(now));
        self.users.retain(|_, user| {
            user.by_address.retain(|_, count| !count.forgotten(now));
            !user.by_address.is_empty() || !user.all.forgotten(now)
        });
    }
}

fn whole_seconds(wait: Duration) -> u64 {
    u64::try_from(wait.as_millis().div_ceil(1000)).unwrap_or(u64::MAX)
}

fn fingerprint(stored_hash: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    stored_hash.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(text: &str) -> ClientNet {
        ClientNet::of(text.parse().unwrap())
    }

    const HASH: Option<&str> = Some("scrypt$a");

    /// Runs one attempt that fails. `Err` is the refusal's wait.
    fn fail(throttle: &mut LoginThrottle, user: &str, from: &str, now: Instant) -> Result<(), u64> {
        throttle.begin(user, net(from), HASH, now).map(drop)
    }

    #[test]
    fn pair_lock_doubles_from_2_s_to_300_s_after_five_free_failures() {
        let mut throttle = LoginThrottle::new();
        let mut now = Instant::now();
        for _ in 0..5 {
            fail(&mut throttle, "Admin", "10.0.0.7", now).unwrap();
        }
        let mut waits = Vec::new();
        for _ in 0..9 {
            fail(&mut throttle, "ADMIN", "10.0.0.7", now).unwrap();
            waits.push(fail(&mut throttle, "admin", "10.0.0.7", now).unwrap_err());
            now += Duration::from_secs(1000);
        }
        assert_eq!(waits, [2, 4, 8, 16, 32, 64, 128, 256, 300]);
    }

    #[test]
    fn concurrent_attempts_are_counted_before_any_finishes() {
        let mut throttle = LoginThrottle::new();
        let now = Instant::now();
        let admitted = (0..200)
            .filter(|_| fail(&mut throttle, "admin", "10.0.0.7", now).is_ok())
            .count();
        assert_eq!(admitted, 6, "five free failures, then the sixth locks");
    }

    #[test]
    fn another_host_cannot_lock_the_owner_out() {
        let mut throttle = LoginThrottle::new();
        let now = Instant::now();
        while fail(&mut throttle, "admin", "10.0.0.66", now).is_ok() {}
        assert!(fail(&mut throttle, "admin", "10.0.0.66", now).is_err());
        assert!(throttle.begin("admin", net("10.0.0.7"), HASH, now).is_ok());
    }

    #[test]
    fn past_fifty_failures_on_a_username_each_failure_locks_but_a_clean_address_still_tries() {
        let mut throttle = LoginThrottle::new();
        let now = Instant::now();
        for host in 0..10 {
            for _ in 0..5 {
                fail(&mut throttle, "admin", &format!("10.0.1.{host}"), now).unwrap();
            }
        }
        let later = now + Duration::from_secs(600);
        fail(&mut throttle, "admin", "10.0.1.0", later).unwrap();
        assert_eq!(
            fail(&mut throttle, "admin", "10.0.1.0", later),
            Err(64),
            "an address with failures has no free failures left"
        );
        fail(&mut throttle, "admin", "10.0.2.1", later).unwrap();
        assert_eq!(
            fail(&mut throttle, "admin", "10.0.2.1", later),
            Err(2),
            "a new address gets one attempt, then locks"
        );
        let attempt = throttle.begin("admin", net("10.0.0.7"), HASH, later);
        assert!(
            attempt.is_ok(),
            "an address with no failures is not refused"
        );
    }

    #[test]
    fn success_takes_its_count_back() {
        let mut throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..5 {
            fail(&mut throttle, "admin", "10.0.0.7", now).unwrap();
        }
        let attempt = throttle.begin("admin", net("10.0.0.7"), HASH, now).unwrap();
        throttle.succeeded(&attempt);
        for _ in 0..6 {
            fail(&mut throttle, "admin", "10.0.0.7", now).unwrap();
        }

        let mut throttle = LoginThrottle::new();
        for i in 0..40 {
            let attempt = throttle
                .begin(&format!("pilot{i}"), net("10.0.0.9"), HASH, now)
                .unwrap();
            throttle.succeeded(&attempt);
        }
        assert!(
            fail(&mut throttle, "admin", "10.0.0.9", now).is_ok(),
            "a control room's successful logins do not lock its address"
        );
    }

    #[test]
    fn address_locks_after_twenty_failures_over_all_usernames() {
        let mut throttle = LoginThrottle::new();
        let now = Instant::now();
        for i in 0..21 {
            fail(&mut throttle, &format!("user{i}"), "10.0.0.7", now).unwrap();
        }
        assert_eq!(fail(&mut throttle, "admin", "10.0.0.7", now), Err(2));
        assert!(fail(&mut throttle, "admin", "10.0.0.8", now).is_ok());
    }

    #[test]
    fn a_new_password_hash_starts_the_username_over() {
        let mut throttle = LoginThrottle::new();
        let now = Instant::now();
        while fail(&mut throttle, "admin", "10.0.0.7", now).is_ok() {}
        let attempt = throttle.begin("admin", net("10.0.0.7"), Some("scrypt$reset"), now);
        assert!(attempt.is_ok(), "a reset lifts the lock");
    }

    #[test]
    fn ipv6_counts_by_64_and_mapped_ipv4_as_ipv4() {
        assert_eq!(net("2001:db8:1:2:aaaa::1"), net("2001:db8:1:2:ffff::9"));
        assert_ne!(net("2001:db8:1:2::1"), net("2001:db8:1:3::1"));
        assert_eq!(net("::ffff:10.0.0.7"), net("10.0.0.7"));
    }

    #[test]
    fn counts_are_forgotten_after_an_hour_without_failures() {
        let mut throttle = LoginThrottle::new();
        let start = Instant::now();
        for _ in 0..6 {
            fail(&mut throttle, "admin", "10.0.0.7", start).unwrap();
        }
        let later = start + Duration::from_secs(3601);
        fail(&mut throttle, "admin", "10.0.0.7", later).unwrap();
        fail(&mut throttle, "admin", "10.0.0.7", later).unwrap();
        throttle.prune(later + Duration::from_secs(3601));
        assert!(throttle.users.is_empty());
        assert!(throttle.addresses.is_empty());
    }

    #[test]
    fn signups_lock_an_address_after_six_and_leave_others_alone() {
        let mut throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..6 {
            assert_eq!(throttle.begin_signup(net("10.0.0.9"), now), Ok(()));
        }
        assert_eq!(throttle.begin_signup(net("10.0.0.9"), now), Err(30));
        assert_eq!(throttle.begin_signup(net("10.0.0.10"), now), Ok(()));
        let later = now + Duration::from_secs(30);
        assert_eq!(throttle.begin_signup(net("10.0.0.9"), later), Ok(()));
        assert_eq!(throttle.begin_signup(net("10.0.0.9"), later), Err(60));
    }
}
