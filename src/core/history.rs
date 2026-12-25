//! Bounded playback history used by `prev` (§4.1).

use std::collections::VecDeque;

use crate::core::track::Track;

/// Tracks actually left behind while moving forward through playback.
///
/// `limit == 0` disables history entirely (prev then falls back to the
/// previous entry in the queue). Oldest entries are evicted first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct History {
    entries: VecDeque<Track>,
    limit: usize,
}

impl History {
    pub fn new(limit: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            limit,
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn is_enabled(&self) -> bool {
        self.limit > 0
    }

    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
        self.trim();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn push(&mut self, track: Track) {
        if self.limit == 0 {
            return;
        }
        if self.entries.len() >= self.limit {
            self.entries.pop_front();
        }
        self.entries.push_back(track);
    }

    pub fn pop(&mut self) -> Option<Track> {
        if self.limit == 0 {
            return None;
        }
        self.entries.pop_back()
    }

    pub fn peek(&self) -> Option<&Track> {
        self.entries.back()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Track> {
        self.entries.iter()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Drop entries that no longer exist in the queue.
    pub fn retain_present(&mut self, tracks: &[Track]) {
        self.entries.retain(|t| tracks.iter().any(|live| live == t));
        self.trim();
    }

    fn trim(&mut self) {
        if self.limit == 0 {
            self.entries.clear();
            return;
        }
        while self.entries.len() > self.limit {
            self.entries.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str) -> Track {
        Track::new(format!("/m/{name}.flac")).with_title(name)
    }

    #[test]
    fn zero_limit_disables_history() {
        let mut h = History::new(0);
        h.push(t("a"));
        assert!(h.is_empty());
        assert_eq!(h.pop(), None);
    }

    #[test]
    fn evicts_oldest_beyond_limit() {
        let mut h = History::new(2);
        h.push(t("a"));
        h.push(t("b"));
        h.push(t("c"));
        assert_eq!(h.len(), 2);
        let names: Vec<_> = h.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(names, vec!["b", "c"]);
        assert_eq!(h.pop().unwrap().title, "c");
        assert_eq!(h.pop().unwrap().title, "b");
        assert_eq!(h.pop(), None);
    }

    #[test]
    fn shrinking_limit_trims_oldest_and_retain_prunes_removed() {
        let mut h = History::new(5);
        for n in ["a", "b", "c", "d"] {
            h.push(t(n));
        }
        h.set_limit(2);
        let names: Vec<_> = h.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(names, vec!["c", "d"]);

        h.retain_present(&[t("d")]);
        let names: Vec<_> = h.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(names, vec!["d"]);
    }
}
