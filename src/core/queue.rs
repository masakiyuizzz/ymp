//! Playback queue state machine (§4.1–4.2).
//!
//! Invariants:
//! - `tracks` is always the playback order; forward movement is `pos + 1`.
//! - `pos` is either `None` or a valid index into `tracks`.
//! - `history` only holds tracks that are still members of `tracks`.
//! - No terminal, audio or UI types are referenced here.

use crate::core::history::History;
use crate::core::mode::{PlaybackMode, PlaybackOrder, Preset, Repeat};
use crate::core::rng::{shuffle, ShuffleRng, SplitMix64};
use crate::core::track::Track;

/// Outcome of an operation that may start (or restart) playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvanceOutcome {
    /// Play the queue entry at `index` from the beginning.
    Play(usize),
    /// Stop playback (end of queue, or nothing to play).
    Stop,
}

impl AdvanceOutcome {
    pub fn index(self) -> Option<usize> {
        match self {
            Self::Play(index) => Some(index),
            Self::Stop => None,
        }
    }

    pub fn is_playing(self) -> bool {
        matches!(self, Self::Play(_))
    }
}

/// Result of removing a queue entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOutcome {
    /// Index out of range; nothing changed.
    NotFound,
    /// A non-current entry was removed; the current track is unchanged
    /// (`pos` was adjusted when the removed entry was before it).
    Removed,
    /// The current entry was removed. `next` is the entry that shifted into
    /// its slot and should start playing; `None` means the last entry was
    /// current and playback must stop (`pos` is now `None`).
    CurrentRemoved { next: Option<usize> },
    /// The removed entry was the last one; the queue is empty and stopped.
    Emptied,
}

/// Queue, current position, mode and bounded history.
#[derive(Debug, Clone)]
pub struct Queue {
    tracks: Vec<Track>,
    pos: Option<usize>,
    mode: PlaybackMode,
    history: History,
    rng: SplitMix64,
}

impl Queue {
    /// Empty queue with a time/entropy-seeded RNG. Use `with_seed` for tests.
    pub fn new(mode: PlaybackMode, history_limit: usize) -> Self {
        Self::with_seed(mode, history_limit, random_seed())
    }

    /// Empty queue with a fixed shuffle seed (deterministic for tests).
    pub fn with_seed(mode: PlaybackMode, history_limit: usize, seed: u64) -> Self {
        Self {
            tracks: Vec::new(),
            pos: None,
            mode,
            history: History::new(history_limit),
            rng: SplitMix64::new(seed),
        }
    }

    pub fn reseed(&mut self, seed: u64) {
        self.rng = SplitMix64::new(seed);
    }

    // ---- accessors -------------------------------------------------------

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    pub fn into_tracks(self) -> Vec<Track> {
        self.tracks
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn pos(&self) -> Option<usize> {
        self.pos
    }

    pub fn current(&self) -> Option<&Track> {
        self.pos.and_then(|i| self.tracks.get(i))
    }

    pub fn track(&self, index: usize) -> Option<&Track> {
        self.tracks.get(index)
    }

    pub fn mode(&self) -> PlaybackMode {
        self.mode
    }

    pub fn order(&self) -> PlaybackOrder {
        self.mode.order
    }

    pub fn repeat(&self) -> Repeat {
        self.mode.repeat
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    pub fn history_limit(&self) -> usize {
        self.history.limit()
    }

    pub fn set_history_limit(&mut self, limit: usize) {
        self.history.set_limit(limit);
    }

    // ---- replacing / restoring the queue --------------------------------

    /// `play_selected` (Enter/l): replace the queue with the visible list
    /// and start playback at `selected`.
    ///
    /// - Seq/One/All: queue keeps the list order, current is `selected`.
    /// - Rev: queue is the reversed list, current is `selected`.
    /// - Shuffle: current is fixed at index 0, the remaining entries are
    ///   shuffled once without repetition.
    ///
    /// History is cleared because it belongs to the previous queue.
    pub fn play_selected(&mut self, mut tracks: Vec<Track>, selected: usize) -> AdvanceOutcome {
        self.history.clear();
        if tracks.is_empty() {
            self.tracks.clear();
            self.pos = None;
            return AdvanceOutcome::Stop;
        }
        let selected = selected.min(tracks.len() - 1);
        match self.mode.order {
            PlaybackOrder::Seq => {
                self.tracks = tracks;
                self.pos = Some(selected);
            }
            PlaybackOrder::Rev => {
                tracks.reverse();
                let pos = tracks.len() - 1 - selected;
                self.tracks = tracks;
                self.pos = Some(pos);
            }
            PlaybackOrder::Shuffle => {
                let current = tracks.remove(selected);
                shuffle(&mut tracks, &mut self.rng);
                tracks.insert(0, current);
                self.tracks = tracks;
                self.pos = Some(0);
            }
        }
        AdvanceOutcome::Play(self.pos.unwrap_or(0))
    }

    /// Raw restore used by session snapshots: order is kept as saved and
    /// `pos` is clamped to the queue length. History starts empty.
    pub fn load(&mut self, tracks: Vec<Track>, pos: Option<usize>) -> Option<usize> {
        self.history.clear();
        self.tracks = tracks;
        let len = self.tracks.len();
        self.pos = match (pos, len) {
            (Some(p), len) if len > 0 => Some(p.min(len - 1)),
            _ => None,
        };
        self.pos
    }

    // ---- queue edits (§4.2) ---------------------------------------------

    /// `play_next` (e): insert right after the current track. Without a
    /// current track the entry goes to the tail. Returns the inserted index.
    pub fn play_next(&mut self, track: Track) -> usize {
        match self.pos {
            Some(p) if p < self.tracks.len() => {
                self.tracks.insert(p + 1, track);
                p + 1
            }
            _ => {
                self.tracks.push(track);
                self.tracks.len() - 1
            }
        }
    }

    /// Insert several tracks (in order) after the current track, or at the
    /// tail when there is no current track. Returns the first inserted index.
    pub fn play_next_many<I>(&mut self, tracks: I) -> Option<usize>
    where
        I: IntoIterator<Item = Track>,
    {
        let items: Vec<Track> = tracks.into_iter().collect();
        if items.is_empty() {
            return None;
        }
        let at = match self.pos {
            Some(p) if p < self.tracks.len() => p + 1,
            _ => self.tracks.len(),
        };
        self.tracks.splice(at..at, items);
        Some(at)
    }

    /// `add_to_queue` (a): append to the tail. Returns the new index.
    pub fn add_to_queue(&mut self, track: Track) -> usize {
        let index = self.tracks.len();
        self.tracks.push(track);
        index
    }

    /// Append several tracks (in order) to the tail. Returns the first index.
    pub fn add_many_to_queue<I>(&mut self, tracks: I) -> Option<usize>
    where
        I: IntoIterator<Item = Track>,
    {
        let items: Vec<Track> = tracks.into_iter().collect();
        if items.is_empty() {
            return None;
        }
        let start = self.tracks.len();
        self.tracks.extend(items);
        Some(start)
    }

    /// `remove_from_queue` (x/Delete). See [`RemoveOutcome`] for how the
    /// current entry is handled when it is the one removed.
    pub fn remove(&mut self, index: usize) -> RemoveOutcome {
        if index >= self.tracks.len() {
            return RemoveOutcome::NotFound;
        }
        self.tracks.remove(index);
        self.history.retain_present(&self.tracks);
        if self.tracks.is_empty() {
            self.pos = None;
            self.history.clear();
            return RemoveOutcome::Emptied;
        }
        match self.pos {
            None => RemoveOutcome::Removed,
            Some(p) if index < p => {
                self.pos = Some(p - 1);
                RemoveOutcome::Removed
            }
            Some(p) if index > p => RemoveOutcome::Removed,
            Some(p) => {
                // Removed the current entry (index == p).
                if p < self.tracks.len() {
                    // The following entry shifted into slot p.
                    self.pos = Some(p);
                    RemoveOutcome::CurrentRemoved { next: Some(p) }
                } else {
                    // Current entry was the last one; nothing follows.
                    self.pos = None;
                    RemoveOutcome::CurrentRemoved { next: None }
                }
            }
        }
    }

    /// Move `from` to `to` (CLI `queue move <FROM> <TO>`), keeping the
    /// current track selected even when it moves. Returns false when either
    /// index is out of range.
    pub fn move_to(&mut self, from: usize, to: usize) -> bool {
        let len = self.tracks.len();
        if from >= len || to >= len {
            return false;
        }
        if from == to {
            return true;
        }
        let current = self.pos;
        let item = self.tracks.remove(from);
        self.tracks.insert(to, item);
        if let Some(p) = current {
            self.pos = Some(if p == from {
                to
            } else if from < p && p <= to {
                p - 1
            } else if to <= p && p < from {
                p + 1
            } else {
                p
            });
        }
        true
    }

    /// Move an entry one slot up (`queue_move_up`, K). False at the top.
    pub fn move_up(&mut self, index: usize) -> bool {
        if index == 0 || index >= self.tracks.len() {
            return false;
        }
        self.move_to(index, index - 1)
    }

    /// Move an entry one slot down (`queue_move_down`, J). False at the end.
    pub fn move_down(&mut self, index: usize) -> bool {
        if index + 1 >= self.tracks.len() {
            return false;
        }
        self.move_to(index, index + 1)
    }

    /// `clear_queue` (Ctrl+U): remove everything and stop.
    pub fn clear(&mut self) {
        self.tracks.clear();
        self.pos = None;
        self.history.clear();
    }

    // ---- playback transitions (§4.1) ------------------------------------

    fn remember_current(&mut self) {
        if let Some(track) = self.current() {
            let track = track.clone();
            self.history.push(track);
        }
    }

    /// Natural end of the current track. `repeat=one` replays it, `repeat=all`
    /// wraps to the head, `repeat=off` stops while keeping queue and current
    /// track information.
    pub fn advance_natural(&mut self) -> AdvanceOutcome {
        self.advance(true)
    }

    /// Manual `next` (n/Tab). Always moves even with `repeat=one`; still wraps
    /// with `repeat=all` and stops at the end with `repeat=off/one`.
    pub fn next(&mut self) -> AdvanceOutcome {
        self.advance(false)
    }

    fn advance(&mut self, auto: bool) -> AdvanceOutcome {
        let len = self.tracks.len();
        if len == 0 {
            self.pos = None;
            return AdvanceOutcome::Stop;
        }
        let Some(p) = self.pos else {
            self.pos = Some(0);
            return AdvanceOutcome::Play(0);
        };
        if auto && self.mode.repeat == Repeat::One {
            return AdvanceOutcome::Play(p);
        }
        if p + 1 < len {
            self.remember_current();
            self.pos = Some(p + 1);
            return AdvanceOutcome::Play(p + 1);
        }
        if self.mode.repeat == Repeat::All {
            // A single-track queue replays itself without cluttering history.
            if len > 1 {
                self.remember_current();
            }
            self.pos = Some(0);
            return AdvanceOutcome::Play(0);
        }
        // End of queue: keep queue and current entry, playback should stop.
        AdvanceOutcome::Stop
    }

    /// Manual `prev` (p/Shift+Tab): prefer the actual previous track from
    /// history, then the previous queue entry, then replay the current head.
    pub fn prev(&mut self) -> AdvanceOutcome {
        if self.tracks.is_empty() {
            self.pos = None;
            return AdvanceOutcome::Stop;
        }
        while let Some(previous) = self.history.pop() {
            if let Some(index) = self.tracks.iter().position(|t| t == &previous) {
                self.pos = Some(index);
                return AdvanceOutcome::Play(index);
            }
        }
        match self.pos {
            Some(p) if p > 0 => {
                self.pos = Some(p - 1);
                AdvanceOutcome::Play(p - 1)
            }
            Some(_) => AdvanceOutcome::Play(0),
            None => {
                self.pos = Some(0);
                AdvanceOutcome::Play(0)
            }
        }
    }

    /// Jump to a queue entry (queue view Enter): the current track is pushed
    /// to history, then `index` becomes current. Returns `None` when the
    /// index is out of range (nothing changes).
    pub fn jump_to(&mut self, index: usize) -> Option<AdvanceOutcome> {
        if index >= self.tracks.len() {
            return None;
        }
        if self.pos != Some(index) {
            self.remember_current();
            self.pos = Some(index);
        }
        Some(AdvanceOutcome::Play(index))
    }

    /// `space` from stopped: replay the retained current entry, or start at
    /// the head when the queue has no current entry yet.
    pub fn play_current(&mut self) -> AdvanceOutcome {
        if self.tracks.is_empty() {
            self.pos = None;
            return AdvanceOutcome::Stop;
        }
        let index = self.pos.unwrap_or(0).min(self.tracks.len() - 1);
        self.pos = Some(index);
        AdvanceOutcome::Play(index)
    }

    // ---- modes (§4.1) ----------------------------------------------------

    /// Apply a mode and rebuild the queue around the current track.
    ///
    /// - Seq/One/All: queue order kept, rotated so current is at index 0.
    /// - Rev: queue reversed, rotated so current is at index 0.
    /// - Shuffle: current fixed at index 0, remaining entries reshuffled once.
    ///
    /// Called unconditionally, so re-selecting `shuffle` reshuffles the rest.
    pub fn set_mode(&mut self, mode: PlaybackMode) -> PlaybackMode {
        self.mode = mode;
        self.rebuild_for_mode();
        self.mode
    }

    /// Preset buttons `1`–`5`: set order+repeat and rebuild the queue.
    pub fn set_preset(&mut self, preset: Preset) -> PlaybackMode {
        self.set_mode(preset.mode())
    }

    /// `m`: cycle presets 1→2→3→4→5→1 and rebuild the queue.
    pub fn cycle_mode(&mut self) -> Preset {
        let current = self
            .mode
            .as_preset()
            .unwrap_or_else(|| Preset::from_order(self.mode.order));
        let next = current.next();
        self.set_mode(next.mode());
        next
    }

    /// `r`: cycle repeat off→all→one→off, keeping order and queue order.
    pub fn cycle_repeat(&mut self) -> Repeat {
        let repeat = self.mode.cycle_repeat();
        repeat
    }

    fn rebuild_for_mode(&mut self) {
        match self.mode.order {
            PlaybackOrder::Seq => {
                if let Some(p) = self.pos {
                    if p < self.tracks.len() {
                        self.tracks.rotate_left(p);
                        self.pos = Some(0);
                    } else {
                        self.pos = None;
                    }
                }
            }
            PlaybackOrder::Rev => {
                if let Some(p) = self.pos {
                    if p < self.tracks.len() {
                        self.tracks.reverse();
                        let at = self.tracks.len() - 1 - p;
                        self.tracks.rotate_left(at);
                        self.pos = Some(0);
                    } else {
                        self.pos = None;
                    }
                } else {
                    self.tracks.reverse();
                }
            }
            PlaybackOrder::Shuffle => {
                if let Some(p) = self.pos {
                    if p < self.tracks.len() {
                        let current = self.tracks.remove(p);
                        shuffle(&mut self.tracks, &mut self.rng);
                        self.tracks.insert(0, current);
                        self.pos = Some(0);
                    } else {
                        self.pos = None;
                        shuffle(&mut self.tracks, &mut self.rng);
                    }
                } else {
                    shuffle(&mut self.tracks, &mut self.rng);
                }
            }
        }
    }
}

fn random_seed() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut rng = SplitMix64::new(now ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    rng.next_u64()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str) -> Track {
        Track::new(format!("/music/{name}.flac"))
            .with_title(name)
            .with_duration_ms(1000)
    }

    fn list(names: &[&str]) -> Vec<Track> {
        names.iter().map(|n| t(n)).collect()
    }

    fn names(q: &Queue) -> Vec<String> {
        q.tracks().iter().map(|t| t.title.clone()).collect()
    }

    fn current_name(q: &Queue) -> Option<String> {
        q.current().map(|t| t.title.clone())
    }

    fn seq_queue(limit: usize) -> Queue {
        Queue::with_seed(PlaybackMode::SEQ, limit, 42)
    }

    #[test]
    fn play_selected_replaces_queue_and_starts_selected() {
        let mut q = seq_queue(100);
        assert_eq!(
            q.play_selected(list(&["a", "b", "c", "d"]), 2),
            AdvanceOutcome::Play(2)
        );
        assert_eq!(names(&q), vec!["a", "b", "c", "d"]);
        assert_eq!(q.pos(), Some(2));
        assert_eq!(current_name(&q).as_deref(), Some("c"));

        // selected too large clamps to the last track
        assert_eq!(q.play_selected(list(&["x", "y"]), 99), AdvanceOutcome::Play(1));
        assert_eq!(current_name(&q).as_deref(), Some("y"));

        // empty list clears everything and stops
        assert_eq!(q.play_selected(Vec::new(), 0), AdvanceOutcome::Stop);
        assert!(q.is_empty());
        assert_eq!(q.pos(), None);
    }

    #[test]
    fn play_selected_reverse_mode_maps_selected_into_reversed_queue() {
        let mut q = Queue::with_seed(PlaybackMode::REV, 100, 1);
        assert_eq!(
            q.play_selected(list(&["a", "b", "c", "d"]), 2),
            AdvanceOutcome::Play(1)
        );
        assert_eq!(names(&q), vec!["d", "c", "b", "a"]);
        assert_eq!(current_name(&q).as_deref(), Some("c"));
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(2));
        assert_eq!(current_name(&q).as_deref(), Some("b"));
    }

    #[test]
    fn play_selected_shuffle_keeps_current_first_without_duplicates() {
        let mut q = Queue::with_seed(PlaybackMode::SHUFFLE, 100, 0x5EED);
        assert_eq!(
            q.play_selected(list(&["a", "b", "c", "d", "e", "f"]), 2),
            AdvanceOutcome::Play(0)
        );
        let order = names(&q);
        assert_eq!(order[0], "c");
        assert_eq!(order.len(), 6);
        let mut sorted = order.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["a", "b", "c", "d", "e", "f"]);
    }

    #[test]
    fn natural_end_honours_repeat_off_all_one() {
        // repeat off stops and keeps queue + current information
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c"]), 0);
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(1));
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(2));
        assert_eq!(q.advance_natural(), AdvanceOutcome::Stop);
        assert_eq!(q.pos(), Some(2));
        assert_eq!(current_name(&q).as_deref(), Some("c"));
        assert_eq!(q.next(), AdvanceOutcome::Stop);
        assert_eq!(names(&q), vec!["a", "b", "c"]);

        // repeat all wraps to the head
        let mut q = Queue::with_seed(PlaybackMode::ALL, 100, 1);
        q.play_selected(list(&["a", "b", "c"]), 0);
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(1));
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(2));
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(0));
        assert_eq!(current_name(&q).as_deref(), Some("a"));
        // prev after the wrap returns to the track that actually played last
        assert_eq!(q.prev(), AdvanceOutcome::Play(2));
        assert_eq!(current_name(&q).as_deref(), Some("c"));

        // single-track queue with repeat all replays that track
        let mut q = Queue::with_seed(PlaybackMode::ALL, 100, 1);
        q.play_selected(list(&["only"]), 0);
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(0));
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(0));
        assert_eq!(q.history_len(), 0);

        // repeat one only affects natural end; manual next still moves on
        let mut q = Queue::with_seed(PlaybackMode::ONE, 100, 1);
        q.play_selected(list(&["a", "b", "c"]), 0);
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(0));
        assert_eq!(q.history_len(), 0);
        assert_eq!(q.next(), AdvanceOutcome::Play(1));
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(1));
        assert_eq!(q.prev(), AdvanceOutcome::Play(0));
    }

    #[test]
    fn prev_prefers_history_then_queue_then_replays_head() {
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c", "d"]), 0);
        assert_eq!(q.next(), AdvanceOutcome::Play(1)); // history [a]
        assert_eq!(q.next(), AdvanceOutcome::Play(2)); // history [a,b]
        assert_eq!(q.history_len(), 2);

        assert_eq!(q.prev(), AdvanceOutcome::Play(1)); // pops b
        assert_eq!(current_name(&q).as_deref(), Some("b"));
        assert_eq!(q.history_len(), 1);

        assert_eq!(q.prev(), AdvanceOutcome::Play(0)); // pops a
        assert_eq!(current_name(&q).as_deref(), Some("a"));
        assert_eq!(q.history_len(), 0);

        // history empty, at queue head: replay current
        assert_eq!(q.prev(), AdvanceOutcome::Play(0));
        assert_eq!(q.pos(), Some(0));

        // forward again pushes a
        assert_eq!(q.next(), AdvanceOutcome::Play(1));
        assert_eq!(q.prev(), AdvanceOutcome::Play(0));

        // queue fallback when starting in the middle (history empty)
        q.play_selected(list(&["a", "b", "c"]), 2);
        assert_eq!(q.prev(), AdvanceOutcome::Play(1));
        assert_eq!(q.prev(), AdvanceOutcome::Play(0));
        assert_eq!(q.prev(), AdvanceOutcome::Play(0));
    }

    #[test]
    fn history_limit_caps_entries_and_zero_disables_it() {
        let mut q = seq_queue(2);
        q.play_selected(list(&["a", "b", "c", "d"]), 0);
        q.next(); // b, history [a]
        q.next(); // c, history [a,b]
        q.next(); // d, history [b,c]
        assert_eq!(q.history_len(), 2);
        assert_eq!(q.prev(), AdvanceOutcome::Play(2)); // c
        assert_eq!(q.prev(), AdvanceOutcome::Play(1)); // b
        assert_eq!(q.prev(), AdvanceOutcome::Play(0)); // queue fallback

        let mut q = seq_queue(0);
        q.play_selected(list(&["a", "b", "c"]), 0);
        q.next();
        q.next();
        assert_eq!(q.history_len(), 0);
        assert_eq!(q.prev(), AdvanceOutcome::Play(1));
        assert_eq!(q.prev(), AdvanceOutcome::Play(0));
    }

    #[test]
    fn shuffle_plays_every_entry_once_and_repeat_all_wraps() {
        let mut q = Queue::with_seed(PlaybackMode::SHUFFLE, 100, 99);
        q.play_selected(list(&["a", "b", "c", "d", "e"]), 0);
        let planned = names(&q);
        assert_eq!(planned[0], "a");

        let mut visited = vec![current_name(&q).unwrap()];
        for step in 1..5 {
            assert_eq!(q.advance_natural(), AdvanceOutcome::Play(step));
            visited.push(current_name(&q).unwrap());
        }
        assert_eq!(visited, planned);
        assert_eq!(q.advance_natural(), AdvanceOutcome::Stop);

        let mut q = Queue::with_seed(
            PlaybackMode::new(PlaybackOrder::Shuffle, Repeat::All),
            100,
            99,
        );
        q.play_selected(list(&["a", "b", "c", "d"]), 0);
        let planned = names(&q);
        for _ in 0..3 {
            q.advance_natural();
        }
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(0));
        assert_eq!(names(&q), planned);
    }

    #[test]
    fn mode_switch_rebuilds_queue_from_current_track() {
        // seq -> rev: reverse then rotate current to the front
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c", "d"]), 2); // current c
        q.set_preset(Preset::Rev);
        assert_eq!(names(&q), vec!["c", "b", "a", "d"]);
        assert_eq!(q.pos(), Some(0));
        assert_eq!(current_name(&q).as_deref(), Some("c"));

        // rev -> seq keeps current at the front after advancing
        assert_eq!(q.next(), AdvanceOutcome::Play(1)); // current b
        q.set_preset(Preset::Seq);
        assert_eq!(names(&q), vec!["b", "a", "d", "c"]);
        assert_eq!(q.pos(), Some(0));
        assert_eq!(current_name(&q).as_deref(), Some("b"));

        // seq rotation with current in the middle
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c", "d"]), 2);
        q.set_preset(Preset::All);
        assert_eq!(names(&q), vec!["c", "d", "a", "b"]);
        assert_eq!(q.mode().repeat, Repeat::All);
        assert_eq!(q.repeat(), Repeat::All);
    }

    #[test]
    fn shuffle_switch_keeps_current_and_reshuffles_remaining() {
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c", "d", "e", "f"]), 0);
        q.next();
        q.next(); // current c
        assert_eq!(current_name(&q).as_deref(), Some("c"));

        q.set_preset(Preset::Shuffle);
        let first = names(&q);
        assert_eq!(first[0], "c");
        let mut sorted = first.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["a", "b", "c", "d", "e", "f"]);
        assert_eq!(q.pos(), Some(0));

        // re-selecting shuffle reshuffles the remaining entries, current stays first
        q.set_preset(Preset::Shuffle);
        let second = names(&q);
        assert_eq!(second[0], "c");
        let mut sorted = second.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["a", "b", "c", "d", "e", "f"]);
        assert_ne!(first, second);
    }

    #[test]
    fn cycle_mode_and_cycle_repeat() {
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c", "d"]), 1); // current b
        assert_eq!(q.cycle_mode(), Preset::Rev);
        assert_eq!(q.mode().order, PlaybackOrder::Rev);
        assert_eq!(current_name(&q).as_deref(), Some("b"));
        assert_eq!(q.pos(), Some(0));

        assert_eq!(q.cycle_mode(), Preset::Shuffle);
        assert_eq!(q.mode().order, PlaybackOrder::Shuffle);
        assert_eq!(current_name(&q).as_deref(), Some("b"));

        assert_eq!(q.cycle_mode(), Preset::One);
        assert_eq!(q.mode(), PlaybackMode::ONE);
        assert_eq!(current_name(&q).as_deref(), Some("b"));

        assert_eq!(q.cycle_mode(), Preset::All);
        assert_eq!(q.mode(), PlaybackMode::ALL);

        assert_eq!(q.cycle_mode(), Preset::Seq);
        assert_eq!(q.mode(), PlaybackMode::SEQ);

        // r cycles repeat while keeping order and queue untouched
        let mut q = Queue::with_seed(PlaybackMode::SHUFFLE, 100, 5);
        q.play_selected(list(&["a", "b", "c", "d"]), 0);
        let before = names(&q);
        let pos_before = q.pos();
        assert_eq!(q.cycle_repeat(), Repeat::All);
        assert_eq!(q.order(), PlaybackOrder::Shuffle);
        assert_eq!(names(&q), before);
        assert_eq!(q.pos(), pos_before);
        assert_eq!(q.cycle_repeat(), Repeat::One);
        assert_eq!(q.cycle_repeat(), Repeat::Off);
        assert_eq!(q.order(), PlaybackOrder::Shuffle);
    }

    #[test]
    fn play_next_inserts_after_current_or_tail() {
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c", "d"]), 1); // current b
        assert_eq!(q.play_next(t("x")), 2);
        assert_eq!(names(&q), vec!["a", "b", "x", "c", "d"]);
        assert_eq!(q.pos(), Some(1));
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(2));
        assert_eq!(current_name(&q).as_deref(), Some("x"));

        assert_eq!(q.play_next_many(list(&["y", "z"])), Some(3));
        assert_eq!(names(&q), vec!["a", "b", "x", "y", "z", "c", "d"]);
        assert_eq!(q.advance_natural(), AdvanceOutcome::Play(3));
        assert_eq!(current_name(&q).as_deref(), Some("y"));
        assert_eq!(q.next(), AdvanceOutcome::Play(4));
        assert_eq!(current_name(&q).as_deref(), Some("z"));
        assert_eq!(q.play_next_many(Vec::new()), None);

        // no current track: insert at the tail
        let mut q = seq_queue(100);
        assert_eq!(q.play_next(t("a")), 0);
        assert_eq!(q.play_next(t("b")), 1);
        assert_eq!(q.pos(), None);
        q.load(list(&["a", "b"]), None);
        assert_eq!(q.play_next(t("c")), 2);
        assert_eq!(names(&q), vec!["a", "b", "c"]);
        assert_eq!(q.pos(), None);
    }

    #[test]
    fn add_to_queue_appends_without_touching_current() {
        let mut q = seq_queue(100);
        assert_eq!(q.add_to_queue(t("a")), 0);
        assert_eq!(q.add_to_queue(t("b")), 1);
        assert_eq!(q.pos(), None);
        assert_eq!(q.add_many_to_queue(list(&["c", "d"])), Some(2));
        assert_eq!(q.add_many_to_queue(Vec::new()), None);
        assert_eq!(names(&q), vec!["a", "b", "c", "d"]);

        q.play_selected(list(&["x", "y"]), 0);
        assert_eq!(q.add_to_queue(t("z")), 2);
        assert_eq!(names(&q), vec!["x", "y", "z"]);
        assert_eq!(q.pos(), Some(0));
        assert_eq!(current_name(&q).as_deref(), Some("x"));
    }

    #[test]
    fn remove_handles_before_after_and_current_entries() {
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c", "d"]), 2); // current c, pos 2

        assert_eq!(q.remove(0), RemoveOutcome::Removed);
        assert_eq!(names(&q), vec!["b", "c", "d"]);
        assert_eq!(q.pos(), Some(1));
        assert_eq!(current_name(&q).as_deref(), Some("c"));

        assert_eq!(q.remove(9), RemoveOutcome::NotFound);
        // remove after current: current index unchanged
        assert_eq!(q.remove(2), RemoveOutcome::Removed);
        assert_eq!(names(&q), vec!["b", "c"]);
        assert_eq!(q.pos(), Some(1));

        // remove current with a following entry: that entry becomes current
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c"]), 1); // current b, pos 1
        assert_eq!(q.remove(1), RemoveOutcome::CurrentRemoved { next: Some(1) });
        assert_eq!(names(&q), vec!["a", "c"]);
        assert_eq!(q.pos(), Some(1));
        assert_eq!(current_name(&q).as_deref(), Some("c"));

        // remove current when it is the last entry: stop, queue remains
        assert_eq!(q.remove(1), RemoveOutcome::CurrentRemoved { next: None });
        assert_eq!(names(&q), vec!["a"]);
        assert_eq!(q.pos(), None);
        assert_eq!(q.current(), None);

        // removing the only remaining entry empties the queue
        assert_eq!(q.remove(0), RemoveOutcome::Emptied);
        assert!(q.is_empty());
        assert_eq!(q.pos(), None);
    }

    #[test]
    fn remove_prunes_history_entries_no_longer_in_queue() {
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c"]), 0);
        q.next(); // b, history [a]
        q.next(); // c, history [a,b]
        assert_eq!(q.history_len(), 2);

        assert_eq!(q.remove(0), RemoveOutcome::Removed); // remove a
        assert_eq!(names(&q), vec!["b", "c"]);
        assert_eq!(q.pos(), Some(1));
        assert_eq!(q.history_len(), 1);
        assert_eq!(q.history().peek().unwrap().title, "b");

        // prev still reaches b through history
        assert_eq!(q.prev(), AdvanceOutcome::Play(0));
        assert_eq!(current_name(&q).as_deref(), Some("b"));
    }

    #[test]
    fn move_follows_current_track() {
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c", "d"]), 1); // current b at 1
        assert!(!q.move_up(0));
        assert!(!q.move_down(3));
        assert!(!q.move_to(0, 9));
        assert!(!q.move_to(9, 0));

        assert!(q.move_up(1));
        assert_eq!(names(&q), vec!["b", "a", "c", "d"]);
        assert_eq!(q.pos(), Some(0));
        assert_eq!(current_name(&q).as_deref(), Some("b"));

        assert!(q.move_down(0));
        assert_eq!(names(&q), vec!["a", "b", "c", "d"]);
        assert_eq!(q.pos(), Some(1));
        assert_eq!(current_name(&q).as_deref(), Some("b"));

        // moving the current entry to the end follows it
        assert!(q.move_to(1, 3));
        assert_eq!(names(&q), vec!["a", "c", "d", "b"]);
        assert_eq!(q.pos(), Some(3));
        assert_eq!(current_name(&q).as_deref(), Some("b"));

        // moving an entry from after current to before current shifts pos
        assert!(q.move_to(3, 0));
        assert_eq!(names(&q), vec!["b", "a", "c", "d"]);
        assert_eq!(q.pos(), Some(0));
        assert_eq!(current_name(&q).as_deref(), Some("b"));

        // moving another entry across the current one adjusts pos
        assert!(q.move_to(0, 2)); // b moves to 2
        assert_eq!(names(&q), vec!["a", "c", "b", "d"]);
        assert_eq!(q.pos(), Some(2));
        assert_eq!(current_name(&q).as_deref(), Some("b"));
        assert!(q.move_to(1, 3)); // c from 1 to 3, current shifts to 1
        assert_eq!(names(&q), vec!["a", "b", "d", "c"]);
        assert_eq!(q.pos(), Some(1));
        assert_eq!(current_name(&q).as_deref(), Some("b"));
        assert!(q.move_to(5, 0) == false);
    }

    #[test]
    fn clear_and_load_behave_like_snapshot_restore() {
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c"]), 0);
        q.next();
        assert_eq!(q.history_len(), 1);

        let restored = q.load(list(&["x", "y", "z"]), Some(1));
        assert_eq!(restored, Some(1));
        assert_eq!(names(&q), vec!["x", "y", "z"]);
        assert_eq!(current_name(&q).as_deref(), Some("y"));
        assert_eq!(q.history_len(), 0);

        // out-of-range positions clamp, empty queue yields no current
        assert_eq!(q.load(list(&["x", "y"]), Some(99)), Some(1));
        assert_eq!(q.load(list(&["x", "y"]), None), None);
        assert_eq!(q.load(Vec::new(), Some(0)), None);

        q.load(list(&["a", "b"]), Some(0));
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.pos(), None);
        assert_eq!(q.current(), None);
        assert_eq!(q.history_len(), 0);
        assert_eq!(q.advance_natural(), AdvanceOutcome::Stop);
        assert_eq!(q.next(), AdvanceOutcome::Stop);
        assert_eq!(q.prev(), AdvanceOutcome::Stop);
    }

    #[test]
    fn jump_to_and_play_current() {
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c"]), 0);
        assert_eq!(q.jump_to(2), Some(AdvanceOutcome::Play(2)));
        assert_eq!(current_name(&q).as_deref(), Some("c"));
        assert_eq!(q.history_len(), 1);
        assert_eq!(q.jump_to(9), None);
        assert_eq!(current_name(&q).as_deref(), Some("c"));

        // prev after jumping returns to the track left behind
        assert_eq!(q.prev(), AdvanceOutcome::Play(0));
        assert_eq!(current_name(&q).as_deref(), Some("a"));

        // repeat one + manual next still moves, then natural end repeats
        let mut q = seq_queue(100);
        q.play_selected(list(&["a", "b", "c"]), 2);
        assert_eq!(q.advance_natural(), AdvanceOutcome::Stop);
        assert_eq!(q.play_current(), AdvanceOutcome::Play(2));

        let mut q = seq_queue(100);
        q.load(list(&["a", "b"]), None);
        assert_eq!(q.play_current(), AdvanceOutcome::Play(0));
        assert_eq!(q.pos(), Some(0));

        let mut empty = seq_queue(100);
        assert_eq!(empty.play_current(), AdvanceOutcome::Stop);
    }
}
