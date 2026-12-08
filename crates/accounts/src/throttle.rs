//! Login attempt limits, the old server's values
//! (`backend/accounts/login_attempt_throttle.py`). Each username and each
//! client address gets some free failures, then an exponential lock. Only
//! process memory holds the counts. A success clears the username's count
//! and leaves the address's.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::time::{Duration, Instant};

struct Policy {
    free_failures: u32,
    base_lock: Duration,
    max_lock: Duration,
    forget_after: Duration,
}

const ACCOUNT: Policy = Policy {
    free_failures: 5,
    base_lock: Duration::from_secs(2),
    max_lock: Duration::from_secs(300),
    forget_after: Duration::from_secs(3600),
};

// A control room logs in many people from one address, so it gets more free
// failures. Only that address is locked, so the cap can be longer.
const ADDRESS: Policy = Policy {
    free_failures: 20,
    base_lock: Duration::from_secs(2),
    max_lock: Duration::from_secs(900),
    forget_after: Duration::from_secs(3600),
};

struct Record {
    failures: u32,
    last_failure: Instant,
    locked_until: Option<Instant>,
}

impl Record {
    fn forgotten(&self, policy: &Policy, now: Instant) -> bool {
        now.duration_since(self.last_failure) > policy.forget_after
            && self.locked_until.is_none_or(|until| now >= until)
    }
}

struct Counter<K> {
    policy: &'static Policy,
    records: HashMap<K, Record>,
}

impl<K: Eq + Hash> Counter<K> {
    fn new(policy: &'static Policy) -> Self {
        Counter {
            policy,
            records: HashMap::new(),
        }
    }

    fn retry_after(&self, key: &K, now: Instant) -> Duration {
        self.records
            .get(key)
            .filter(|record| !record.forgotten(self.policy, now))
            .and_then(|record| record.locked_until)
            .map_or(Duration::ZERO, |until| until.saturating_duration_since(now))
    }

    fn note_failure(&mut self, key: K, now: Instant) {
        let policy = self.policy;
        let record = self.records.entry(key).or_insert(Record {
            failures: 0,
            last_failure: now,
            locked_until: None,
        });
        if record.forgotten(policy, now) {
            record.failures = 0;
            record.locked_until = None;
        }
        record.failures += 1;
        record.last_failure = now;
        let over = record.failures.saturating_sub(policy.free_failures);
        if over > 0 {
            let doublings = (over - 1).min(16);
            let lock = (policy.base_lock * (1 << doublings)).min(policy.max_lock);
            record.locked_until = Some(now + lock);
        }
    }

    fn clear(&mut self, key: &K) {
        self.records.remove(key);
    }

    fn prune(&mut self, now: Instant) {
        let policy = self.policy;
        self.records
            .retain(|_, record| !record.forgotten(policy, now));
    }
}

pub(crate) struct LoginThrottle {
    accounts: Counter<String>,
    addresses: Counter<IpAddr>,
}

impl LoginThrottle {
    pub(crate) fn new() -> Self {
        LoginThrottle {
            accounts: Counter::new(&ACCOUNT),
            addresses: Counter::new(&ADDRESS),
        }
    }

    /// Whole seconds until a login for `username` from `address` is allowed
    /// again, rounded up. Zero when it is allowed now.
    pub(crate) fn retry_after_s(&self, username: &str, address: IpAddr, now: Instant) -> u64 {
        let wait = self
            .accounts
            .retry_after(&account_key(username), now)
            .max(self.addresses.retry_after(&address, now));
        u64::try_from(wait.as_millis().div_ceil(1000)).unwrap_or(u64::MAX)
    }

    pub(crate) fn note_failure(&mut self, username: &str, address: IpAddr, now: Instant) {
        self.accounts.note_failure(account_key(username), now);
        self.addresses.note_failure(address, now);
    }

    pub(crate) fn note_success(&mut self, username: &str) {
        self.accounts.clear(&account_key(username));
    }

    /// Drops counts old enough to be forgotten, so many distinct usernames
    /// cannot grow the table without bound.
    pub(crate) fn prune(&mut self, now: Instant) {
        self.accounts.prune(now);
        self.addresses.prune(now);
    }
}

fn account_key(username: &str) -> String {
    username.trim().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 7));
    const OTHER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 8));

    #[test]
    fn account_lock_doubles_from_2_s_to_300_s_after_five_free_failures() {
        let mut throttle = LoginThrottle::new();
        let mut now = Instant::now();
        let mut locks = Vec::new();
        for _ in 0..12 {
            throttle.note_failure("Admin", OTHER, now);
            locks.push(throttle.retry_after_s("admin", HOME, now));
            now += Duration::from_secs(1000);
        }
        assert_eq!(locks, [0, 0, 0, 0, 0, 2, 4, 8, 16, 32, 64, 128]);
        throttle.note_failure("admin", OTHER, now);
        throttle.note_failure("admin", OTHER, now);
        assert_eq!(throttle.retry_after_s(" ADMIN ", HOME, now), 300);
    }

    #[test]
    fn address_locks_after_twenty_failures_and_survives_a_success() {
        let mut throttle = LoginThrottle::new();
        let now = Instant::now();
        for i in 0..20 {
            throttle.note_failure(&format!("user{i}"), HOME, now);
        }
        assert_eq!(throttle.retry_after_s("admin", HOME, now), 0);
        throttle.note_failure("user20", HOME, now);
        assert_eq!(throttle.retry_after_s("admin", HOME, now), 2);
        assert_eq!(throttle.retry_after_s("admin", OTHER, now), 0);
        throttle.note_success("admin");
        assert_eq!(throttle.retry_after_s("admin", HOME, now), 2);
    }

    #[test]
    fn counts_are_forgotten_after_an_hour_without_failures() {
        let mut throttle = LoginThrottle::new();
        let start = Instant::now();
        for _ in 0..5 {
            throttle.note_failure("admin", HOME, start);
        }
        let later = start + Duration::from_secs(3601);
        throttle.note_failure("admin", HOME, later);
        assert_eq!(throttle.retry_after_s("admin", HOME, later), 0);
        throttle.prune(later + Duration::from_secs(3601));
        assert!(throttle.accounts.records.is_empty());
    }
}
