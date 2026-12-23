//! Failed pairing codes and device keys, counted per address (ADR-005).
//!
//! An address that fails [`MAX_FAILURES`] times within [`WINDOW`] is refused
//! without its code or key being looked at until the oldest of those failures
//! is a window old. Other addresses are not affected; an IPv6 network of 64
//! bits counts as one ([`caller`]), since whoever has one address of it has
//! them all. The count lives in
//! memory: a restart forgets it, which a guesser gains nothing from, since a
//! 128-bit code or a 256-bit key cannot be guessed in a few tries.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use super::doorway::caller;

/// How many failures an address may have within [`WINDOW`].
pub const MAX_FAILURES: usize = 5;

/// The window failures are counted in.
pub const WINDOW: Duration = Duration::from_secs(60);

/// How many addresses are remembered at once; past it the quietest are
/// forgotten first, so a flood of addresses cannot grow the table.
const MAX_ADDRESSES: usize = 4096;

/// Failures per address.
#[derive(Debug)]
pub struct RateLimiter {
    max: usize,
    window: Duration,
    failures: HashMap<IpAddr, VecDeque<Instant>>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(MAX_FAILURES, WINDOW)
    }
}

impl RateLimiter {
    pub fn new(max: usize, window: Duration) -> Self {
        Self {
            max: max.max(1),
            window,
            failures: HashMap::new(),
        }
    }

    /// `None` when `address` may try now, else how long until it may.
    pub fn check(&mut self, address: IpAddr, now: Instant) -> Option<Duration> {
        let address = caller(address);
        let failures = self.failures.get_mut(&address)?;
        expire(failures, now, self.window);
        if failures.is_empty() {
            self.failures.remove(&address);
            return None;
        }
        if failures.len() < self.max {
            return None;
        }
        let oldest = failures.front().copied()?;
        Some((oldest + self.window).saturating_duration_since(now))
    }

    /// Counts a failed code or key from `address`.
    pub fn fail(&mut self, address: IpAddr, now: Instant) {
        let address = caller(address);
        if !self.failures.contains_key(&address) && self.failures.len() >= MAX_ADDRESSES {
            self.prune(now);
        }
        let failures = self.failures.entry(address).or_default();
        expire(failures, now, self.window);
        failures.push_back(now);
        while failures.len() > self.max {
            failures.pop_front();
        }
    }

    /// Forgets expired failures, then, if the table is still full, the
    /// addresses whose last failure is oldest.
    fn prune(&mut self, now: Instant) {
        let window = self.window;
        self.failures.retain(|_, failures| {
            expire(failures, now, window);
            !failures.is_empty()
        });
        if self.failures.len() < MAX_ADDRESSES {
            return;
        }
        let mut last: Vec<(Instant, IpAddr)> = self
            .failures
            .iter()
            .filter_map(|(address, failures)| Some((*failures.back()?, *address)))
            .collect();
        last.sort();
        for (_, address) in last.iter().take(MAX_ADDRESSES / 4) {
            self.failures.remove(address);
        }
    }
}

fn expire(failures: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while failures
        .front()
        .is_some_and(|at| now.saturating_duration_since(*at) >= window)
    {
        failures.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_held_back_after_its_failures_and_others_are_not() {
        let mut limiter = RateLimiter::new(3, Duration::from_secs(60));
        let start = Instant::now();
        let guesser: IpAddr = [192, 0, 2, 1].into();
        let other: IpAddr = [192, 0, 2, 2].into();
        for second in 0..3 {
            let now = start + Duration::from_secs(second);
            assert_eq!(limiter.check(guesser, now), None);
            limiter.fail(guesser, now);
        }
        let now = start + Duration::from_secs(10);
        assert_eq!(limiter.check(guesser, now), Some(Duration::from_secs(50)));
        assert_eq!(limiter.check(other, now), None);
        // The oldest failure leaves the window, and one more try is allowed.
        assert_eq!(
            limiter.check(guesser, start + Duration::from_secs(60)),
            None
        );
        limiter.fail(guesser, start + Duration::from_secs(60));
        assert_eq!(
            limiter.check(guesser, start + Duration::from_secs(60)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            limiter.check(guesser, start + Duration::from_secs(200)),
            None
        );
        assert!(limiter.failures.is_empty(), "forgotten once quiet");
    }

    #[test]
    fn a_guesser_does_not_start_over_with_the_next_address_of_its_network() {
        let mut limiter = RateLimiter::new(3, WINDOW);
        let now = Instant::now();
        for n in 1..=3_u16 {
            let address: IpAddr = format!("2001:db8:0:7::{n:x}").parse().unwrap();
            assert_eq!(limiter.check(address, now), None);
            limiter.fail(address, now);
        }
        assert!(
            limiter
                .check("2001:db8:0:7:aaaa::9".parse().unwrap(), now)
                .is_some()
        );
        assert_eq!(
            limiter.check("2001:db8:0:8::1".parse().unwrap(), now),
            None,
            "another network is another caller"
        );
        // Two IPv4 callers of a dual-stack socket are not one network.
        for _ in 0..3 {
            limiter.fail("::ffff:192.0.2.1".parse().unwrap(), now);
        }
        assert!(limiter.check([192, 0, 2, 1].into(), now).is_some());
        assert_eq!(
            limiter.check("::ffff:192.0.2.2".parse().unwrap(), now),
            None
        );
    }

    #[test]
    fn the_table_stays_bounded() {
        let mut limiter = RateLimiter::default();
        let now = Instant::now();
        for n in 0..(MAX_ADDRESSES as u32 + 10) {
            limiter.fail(IpAddr::from(n.to_be_bytes()), now);
        }
        assert!(limiter.failures.len() <= MAX_ADDRESSES);
    }
}
