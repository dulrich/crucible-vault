//! The writer's echo records: how the watcher recognises (and drops) the writer's own writes.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::hash::ContentHash;

const ECHO_CAP: usize = 4096;

/// How a matched echo is handled: the event is always dropped (the writer emitted it); an
/// `Unindexed` echo additionally re-applies the change to the index, because the writer's own
/// index update failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Echo {
    Indexed,
    Unindexed,
}

/// The writer's own recent writes: path → (hash after (`None` = removed), indexed?, when). A
/// watcher fs change matching one is the writer's own mutation, which the writer already reported
/// itself (plan note-path-continuity D1): the watcher drops it and never synthesizes a daemon event.
#[derive(Debug)]
pub(crate) struct Echoes {
    map: HashMap<String, (Option<ContentHash>, Echo, Instant)>,
    ttl: Duration,
}

impl Echoes {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            map: HashMap::new(),
            ttl,
        }
    }

    fn expire(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.map
            .retain(|_, (_, _, at)| now.duration_since(*at) < ttl);
    }

    pub(crate) fn register(&mut self, path: &str, after: Option<ContentHash>, kind: Echo) {
        let now = Instant::now();
        self.expire(now);
        if self.map.len() >= ECHO_CAP
            && let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, (_, _, at))| *at)
                .map(|(k, _)| k.clone())
        {
            self.map.remove(&oldest);
        }
        self.map.insert(path.to_string(), (after, kind, now));
    }

    /// Drops the echo of `path`: something later than the recorded write is there now.
    pub(crate) fn forget(&mut self, path: &str) {
        self.map.remove(path);
    }

    /// Whether the writer itself recently removed `path` (not consumed).
    pub(super) fn is_removal(&self, path: &str) -> bool {
        self.map.get(path).is_some_and(|(h, _, _)| h.is_none())
    }

    /// Whether the writer recently left `path` holding content `h` (not consumed).
    pub(super) fn is_written(&mut self, path: &str, h: &ContentHash) -> bool {
        self.expire(Instant::now());
        self.map
            .get(path)
            .is_some_and(|(e, _, _)| e.as_ref() == Some(h))
    }

    /// Whether `path`'s current state `cur` is the writer's echo (consumed on match).
    pub(crate) fn take_match(&mut self, path: &str, cur: Option<&ContentHash>) -> Option<Echo> {
        self.expire(Instant::now());
        if self
            .map
            .get(path)
            .is_some_and(|(h, _, _)| h.as_ref() == cur)
        {
            return self.map.remove(path).map(|(_, k, _)| k);
        }
        None
    }
}
