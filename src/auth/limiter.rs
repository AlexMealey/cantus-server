use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr},
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::error::ApiError;

const WINDOW: Duration = Duration::from_secs(15 * 60);
const PER_ACCOUNT: u32 = 8;
const PER_ADDRESS: u32 = 30;
const MAX_ENTRIES: usize = 10_000;

type Key = (IpAddr, Option<String>);

/// Limits password guesses. Attempts are counted by address, never by account
/// alone, so that nobody can lock someone else out.
#[derive(Default)]
pub struct Limiter(Mutex<HashMap<Key, (Instant, u32)>>);

impl Limiter {
    /// Counts an attempt before it is checked, so parallel guesses count too.
    pub fn attempt(&self, address: IpAddr, username: &str) -> Result<(), ApiError> {
        self.attempt_at(address, username, Instant::now())
    }

    fn attempt_at(&self, address: IpAddr, username: &str, now: Instant) -> Result<(), ApiError> {
        let mut entries = self.0.lock().unwrap();
        let expired = |started: Instant| now.duration_since(started) >= WINDOW;
        if entries.len() >= MAX_ENTRIES {
            entries.retain(|_, (started, _)| !expired(*started));
            if entries.len() >= MAX_ENTRIES {
                entries.clear();
            }
        }
        let keys = keys(address, username);
        for (key, limit) in keys.iter().zip([PER_ACCOUNT, PER_ADDRESS]) {
            if let Some((started, count)) = entries.get(key)
                && !expired(*started)
                && *count >= limit
            {
                return Err(ApiError::RateLimited);
            }
        }
        for key in keys {
            let entry = entries.entry(key).or_insert((now, 0));
            if expired(entry.0) {
                *entry = (now, 0);
            }
            entry.1 += 1;
        }
        Ok(())
    }

    /// Takes back an attempt that turned out to be the right password.
    pub fn succeeded(&self, address: IpAddr, username: &str) {
        let mut entries = self.0.lock().unwrap();
        let [account, address] = keys(address, username);
        entries.remove(&account);
        if let Some((_, count)) = entries.get_mut(&address) {
            *count = count.saturating_sub(1);
        }
    }
}

fn keys(address: IpAddr, username: &str) -> [Key; 2] {
    // One IPv6 customer controls at least a whole /64 network.
    let network = match address {
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => ip.into(),
            None => Ipv6Addr::from(u128::from(ip) & !u128::from(u64::MAX)).into(),
        },
        ip => ip,
    };
    // Long input must not be kept in memory.
    let username = username.chars().take(64).collect();
    [(network, Some(username)), (network, None)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guesses_are_limited_per_account_and_address() {
        let limiter = Limiter::default();
        let start = Instant::now();
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        for _ in 0..PER_ACCOUNT {
            limiter.attempt_at(ip("2001:db8::1"), "ana", start).unwrap();
        }
        assert!(limiter.attempt_at(ip("2001:db8::2"), "ana", start).is_err());
        assert!(limiter.attempt_at(ip("192.0.2.1"), "ana", start).is_ok());
        assert!(limiter.attempt_at(ip("2001:db8::1"), "ben", start).is_ok());

        for n in 0..PER_ADDRESS {
            let _ = limiter.attempt_at(ip("2001:db8::1"), &format!("user{n}"), start);
        }
        assert!(limiter.attempt_at(ip("2001:db8::1"), "new", start).is_err());
        assert!(
            limiter
                .attempt_at(ip("2001:db8::1"), "ana", start + WINDOW)
                .is_ok()
        );
    }

    #[test]
    fn a_successful_login_clears_the_account() {
        let limiter = Limiter::default();
        let ip = "192.0.2.1".parse().unwrap();
        for _ in 0..PER_ADDRESS * 2 {
            limiter.attempt(ip, "ana").unwrap();
            limiter.succeeded(ip, "ana");
        }
    }
}
