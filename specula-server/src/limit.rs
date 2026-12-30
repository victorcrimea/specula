//! A sliding-window rate limit per key, shared by flares and chat. A request
//! passes only when every key it is charged to is under its maximum, and
//! then counts against all of them, so a refused request never spends a
//! shared budget.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::hash::Hash;
use std::time::Duration;
use std::time::Instant;

/// A sweep scans every sender, so it waits until the map has grown past what
/// one match normally holds and until a whole scope has passed since the last.
const SWEEP_KEYS: usize = 256;

pub struct Limiter<K> {
    scope: Duration,
    sent: HashMap<K, VecDeque<Instant>>,
    last_sweep: Option<Instant>,
}

impl<K: Clone + Eq + Hash> Limiter<K> {
    pub fn new(scope: Duration) -> Self {
        Limiter {
            scope,
            sent: HashMap::new(),
            last_sweep: None,
        }
    }

    fn prune(times: &mut VecDeque<Instant>, now: Instant, scope: Duration) {
        while times
            .front()
            .is_some_and(|at| now.duration_since(*at) > scope)
        {
            times.pop_front();
        }
    }

    /// `keys` pairs each key with its maximum within the scope.
    pub fn allow(&mut self, keys: &[(K, usize)], now: Instant) -> bool {
        let scope = self.scope;
        for (key, _) in keys {
            if let Some(times) = self.sent.get_mut(key) {
                Self::prune(times, now, scope);
            }
            if self.sent.get(key).is_some_and(VecDeque::is_empty) {
                self.sent.remove(key);
            }
        }
        if self.sent.len() > SWEEP_KEYS
            && self
                .last_sweep
                .is_none_or(|at| now.duration_since(at) >= scope)
        {
            self.sent.retain(|_, times| {
                Self::prune(times, now, scope);
                !times.is_empty()
            });
            self.last_sweep = Some(now);
        }
        if keys.iter().any(|(key, maximum)| {
            self.sent
                .get(key)
                .is_some_and(|times| times.len() >= *maximum)
        }) {
            return false;
        }
        for (key, _) in keys {
            self.sent.entry(key.clone()).or_default().push_back(now);
        }
        true
    }
}
