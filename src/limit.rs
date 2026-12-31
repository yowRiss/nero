//! Per-client request rate limiting (RL-01 to RL-03).
//!
//! Every limited route has one token bucket per client, shared by all workers.
//! A bucket is stored as a single number, the time at which it will be full
//! again: with `T` between two tokens, each request moves that time `T` ahead,
//! and a request is refused when less than one token would be left.
//!
//! Clients live in a table of fixed size, so memory stays bounded no matter how
//! many addresses send requests. A client can only be in the few slots its hash
//! selects. When they are all taken, the client closest to a full bucket is
//! forgotten, which costs the least accuracy.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Instant;

/// Clients tracked per route. A slot takes 16 bytes, so a table takes at most
/// 1 MiB, and only the parts in use occupy memory.
pub const MAX_CLIENTS: usize = 65_536;
/// Slots a client can be in.
const WAYS: usize = 8;
/// Locks per table, so that workers rarely wait for each other.
const SHARDS: usize = 64;
const SETS_PER_SHARD: usize = MAX_CLIENTS / WAYS / SHARDS;

/// `rate_limit` options of a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimit {
    /// Tokens added per second.
    pub requests_per_second: u32,
    /// Size of the bucket: requests that may arrive at once after a pause.
    pub burst: u32,
}

/// A client, and when its bucket is full in nanoseconds since `started`. An
/// unused slot is all zero, which is the same as a client with a full bucket.
type Slot = [u64; 2];

/// The buckets of one route.
pub struct RateLimiter {
    limit: RateLimit,
    /// Nanoseconds between two tokens.
    interval: u64,
    started: Instant,
    hasher: RandomState,
    shards: Vec<Mutex<Vec<Slot>>>,
}

impl std::fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.limit.fmt(f)
    }
}

impl RateLimiter {
    pub fn new(limit: RateLimit) -> Self {
        RateLimiter {
            limit,
            interval: 1_000_000_000 / u64::from(limit.requests_per_second.max(1)),
            started: Instant::now(),
            // Seeded randomly, so clients cannot choose addresses that collide.
            hasher: RandomState::new(),
            shards: (0..SHARDS)
                .map(|_| Mutex::new(vec![[0; 2]; SETS_PER_SHARD * WAYS]))
                .collect(),
        }
    }

    pub fn limit(&self) -> RateLimit {
        self.limit
    }

    /// Take a token for `client`. When there is none, the error is the number
    /// of whole seconds after which there will be one.
    pub fn check(&self, client: IpAddr, now: Instant) -> Result<(), u64> {
        let now = now.saturating_duration_since(self.started).as_nanos() as u64;
        let key = client_key(client);
        let hash = self.hasher.hash_one(key) as usize;
        let shard = &self.shards[hash % SHARDS];
        let set = hash / SHARDS % SETS_PER_SHARD * WAYS;
        // The table is valid after every statement, even if a holder panicked.
        let mut slots = shard.lock().unwrap_or_else(|err| err.into_inner());
        let slots = &mut slots[set..set + WAYS];

        let known = slots.iter().position(|slot| slot[0] == key);
        let full_at = known.map_or(0, |index| slots[index][1]).max(now);
        let allowance = self.interval * u64::from(self.limit.burst.max(1) - 1);
        let wait = (full_at - now).saturating_sub(allowance);
        if wait > 0 {
            return Err(wait.div_ceil(1_000_000_000));
        }
        let index = known.unwrap_or_else(|| {
            let oldest = (0..WAYS).min_by_key(|&index| slots[index][1]);
            oldest.unwrap_or(0)
        });
        slots[index] = [key, full_at + self.interval];
        Ok(())
    }
}

/// What counts as one client: an IPv4 address or an IPv6 /64 network, because a
/// single IPv6 host usually has a whole /64 to pick addresses from.
fn client_key(client: IpAddr) -> u64 {
    match client.to_canonical() {
        // No client has an address in ffff:ffff::/32 (multicast).
        IpAddr::V4(ip) => 0xffff_ffff_0000_0000 | u64::from(ip.to_bits()),
        IpAddr::V6(ip) => (ip.to_bits() >> 64) as u64,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn limiter(requests_per_second: u32, burst: u32) -> RateLimiter {
        RateLimiter::new(RateLimit {
            requests_per_second,
            burst,
        })
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn a_burst_passes_and_then_the_rate_applies() {
        let limiter = limiter(5, 10);
        let start = Instant::now();
        let client = ip("192.0.2.1");
        for _ in 0..10 {
            assert_eq!(limiter.check(client, start), Ok(()));
        }
        assert_eq!(limiter.check(client, start), Err(1));
        // One token every 200 ms; refused requests do not cost any.
        let later = start + Duration::from_millis(201);
        assert_eq!(limiter.check(client, later), Ok(()));
        assert_eq!(limiter.check(client, later), Err(1));
        // After a long pause the bucket holds `burst` tokens, not more.
        let much_later = start + Duration::from_secs(3600);
        for _ in 0..10 {
            assert_eq!(limiter.check(client, much_later), Ok(()));
        }
        assert!(limiter.check(client, much_later).is_err());
    }

    #[test]
    fn retry_after_is_long_enough_and_not_a_second_longer() {
        let limiter = limiter(1, 3);
        let start = Instant::now();
        let client = ip("192.0.2.1");
        for _ in 0..3 {
            assert_eq!(limiter.check(client, start), Ok(()));
        }
        let half = start + Duration::from_millis(500);
        assert_eq!(limiter.check(client, half), Err(1));
        assert_eq!(
            limiter.check(client, start + Duration::from_secs(1)),
            Ok(())
        );
    }

    #[test]
    fn clients_are_counted_by_ipv4_address_and_ipv6_network() {
        let limiter = limiter(1, 1);
        let now = Instant::now();
        assert_eq!(limiter.check(ip("192.0.2.1"), now), Ok(()));
        assert_eq!(limiter.check(ip("192.0.2.2"), now), Ok(()));
        assert!(limiter.check(ip("::ffff:192.0.2.1"), now).is_err());
        assert_eq!(limiter.check(ip("2001:db8:0:1::1"), now), Ok(()));
        assert!(limiter.check(ip("2001:db8:0:1:ffff::9"), now).is_err());
        assert_eq!(limiter.check(ip("2001:db8:0:2::1"), now), Ok(()));
        // Its /64 is zero, like the key of an unused slot.
        assert_eq!(limiter.check(ip("::1"), now), Ok(()));
        assert!(limiter.check(ip("::1"), now).is_err());
    }

    #[test]
    fn many_clients_do_not_grow_the_table_or_reset_a_busy_one() {
        let limiter = limiter(1, 1000);
        let now = Instant::now();
        let busy = ip("192.0.2.1");
        for _ in 0..1000 {
            assert_eq!(limiter.check(busy, now), Ok(()));
        }
        for client in 0..4 * MAX_CLIENTS as u32 {
            let client = IpAddr::from((0x0a00_0000 + client).to_be_bytes());
            assert_eq!(limiter.check(client, now), Ok(()));
        }
        assert!(limiter.check(busy, now).is_err());
        let slots: usize = limiter
            .shards
            .iter()
            .map(|shard| shard.lock().unwrap().capacity())
            .sum();
        assert_eq!(slots, MAX_CLIENTS);
    }

    #[test]
    fn threads_share_one_bucket() {
        let limiter = limiter(1, 500);
        let now = Instant::now();
        let passed = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        (0..500)
                            .filter(|_| limiter.check(ip("192.0.2.1"), now).is_ok())
                            .count()
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .sum::<usize>()
        });
        assert_eq!(passed, 500);
    }
}
