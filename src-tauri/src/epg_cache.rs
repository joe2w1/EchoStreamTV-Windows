//! Guide data fetched from an Xtream server for channels the imported guide does not cover
//! (P2-18): at most `capacity` entries, the least recently used dropped first, each kept for
//! `ttl_ms`. It used to be a map that only grew: one entry per channel and per guide range shown.

use std::collections::{BTreeMap, HashMap};

use crate::models::EpgProgram;

pub struct EpgFallbackCache {
    capacity: usize,
    ttl_ms: i64,
    /// Bumped on every use; an entry's last use orders `by_use`.
    tick: u64,
    entries: HashMap<String, Entry>,
    by_use: BTreeMap<u64, String>,
}

struct Entry {
    stored_at_ms: i64,
    used: u64,
    programs: Vec<EpgProgram>,
}

impl EpgFallbackCache {
    pub fn new(capacity: usize, ttl_ms: i64) -> Self {
        Self { capacity: capacity.max(1), ttl_ms, tick: 0, entries: HashMap::new(), by_use: BTreeMap::new() }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The programmes stored under `key` if they are younger than the TTL; marks them used.
    /// An expired entry is dropped.
    pub fn get(&mut self, key: &str, now_ms: i64) -> Option<Vec<EpgProgram>> {
        let fresh = now_ms - self.entries.get(key)?.stored_at_ms < self.ttl_ms;
        if !fresh {
            self.remove(key);
            return None;
        }
        self.tick += 1;
        let tick = self.tick;
        let e = self.entries.get_mut(key)?;
        self.by_use.remove(&e.used);
        e.used = tick;
        self.by_use.insert(tick, key.to_string());
        Some(e.programs.clone())
    }

    /// Stores `programs` under `key`, dropping the least recently used entries above capacity.
    pub fn put(&mut self, key: String, now_ms: i64, programs: Vec<EpgProgram>) {
        self.remove(&key);
        self.tick += 1;
        self.by_use.insert(self.tick, key.clone());
        self.entries.insert(key, Entry { stored_at_ms: now_ms, used: self.tick, programs });
        while self.entries.len() > self.capacity {
            let Some((_, oldest)) = self.by_use.pop_first() else { break };
            self.entries.remove(&oldest);
        }
    }

    fn remove(&mut self, key: &str) {
        if let Some(e) = self.entries.remove(key) {
            self.by_use.remove(&e.used);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progs(title: &str) -> Vec<EpgProgram> {
        vec![EpgProgram {
            id: title.into(),
            source_id: "s".into(),
            channel_tvg_id: "c".into(),
            title: title.into(),
            description: String::new(),
            start_utc_ms: 0,
            stop_utc_ms: 1,
            category: String::new(),
            episode: String::new(),
            poster_url: String::new(),
        }]
    }

    #[test]
    fn scrolling_ten_thousand_channels_keeps_at_most_the_capacity() {
        let mut c = EpgFallbackCache::new(2_000, 300_000);
        for i in 0..10_000 {
            c.put(format!("ch{i}:short"), 1_000 + i as i64, progs(&format!("p{i}")));
            assert!(c.len() <= 2_000);
        }
        assert_eq!(c.len(), 2_000);
        assert_eq!(c.by_use.len(), 2_000);
        // the newest 2,000 are kept, the older ones dropped
        assert!(c.get("ch7999:short", 20_000).is_none());
        assert_eq!(c.get("ch8000:short", 20_000).unwrap()[0].title, "p8000");
        assert_eq!(c.get("ch9999:short", 20_000).unwrap()[0].title, "p9999");
    }

    #[test]
    fn a_used_entry_outlives_unused_ones_and_an_expired_one_is_dropped() {
        let mut c = EpgFallbackCache::new(3, 300_000);
        for k in ["a", "b", "c"] {
            c.put(k.into(), 0, progs(k));
        }
        assert!(c.get("a", 1).is_some()); // a is now the most recently used
        c.put("d".into(), 2, progs("d")); // drops b, the least recently used
        assert!(c.get("b", 3).is_none());
        assert!(c.get("a", 3).is_some() && c.get("c", 3).is_some() && c.get("d", 3).is_some());
        // replacing a key keeps one entry for it
        c.put("d".into(), 4, progs("d2"));
        assert_eq!((c.len(), c.by_use.len()), (3, 3));
        assert_eq!(c.get("d", 5).unwrap()[0].title, "d2");
        // past the TTL it is gone, and its slot is free
        assert!(c.get("a", 300_000).is_none());
        assert_eq!((c.len(), c.by_use.len()), (2, 2));
        assert!(!c.is_empty());
    }
}
