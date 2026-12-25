//! Playback order, repeat and the five compatibility presets (§4.1).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// How the queue is traversed. The queue is rebuilt whenever this changes, so
/// playback always advances to `pos + 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackOrder {
    Seq,
    Rev,
    Shuffle,
}

impl PlaybackOrder {
    pub const ALL: [PlaybackOrder; 3] = [Self::Seq, Self::Rev, Self::Shuffle];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Seq => "seq",
            Self::Rev => "rev",
            Self::Shuffle => "shuffle",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "seq" => Some(Self::Seq),
            "rev" => Some(Self::Rev),
            "shuffle" => Some(Self::Shuffle),
            _ => None,
        }
    }
}

impl fmt::Display for PlaybackOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PlaybackOrder {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown playback order {s:?}; allowed: seq | rev | shuffle"))
    }
}

/// What happens when the current track reaches its natural end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    Off,
    All,
    One,
}

impl Repeat {
    pub const ALL: [Repeat; 3] = [Self::Off, Self::All, Self::One];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::All => "all",
            Self::One => "one",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "off" => Some(Self::Off),
            "all" => Some(Self::All),
            "one" => Some(Self::One),
            _ => None,
        }
    }

    /// `r` cycles repeat off → all → one → off.
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }
}

impl fmt::Display for Repeat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Repeat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown repeat mode {s:?}; allowed: off | all | one"))
    }
}

/// The five UI/CLI presets (keys `1`–`5`, `m`, `--mode`, `-m`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    #[default]
    Seq,
    Rev,
    Shuffle,
    One,
    All,
}

impl Preset {
    pub const ALL: [Preset; 5] = [Self::Seq, Self::Rev, Self::Shuffle, Self::One, Self::All];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Seq => "seq",
            Self::Rev => "rev",
            Self::Shuffle => "shuffle",
            Self::One => "one",
            Self::All => "all",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "seq" => Some(Self::Seq),
            "rev" => Some(Self::Rev),
            "shuffle" => Some(Self::Shuffle),
            "one" => Some(Self::One),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    /// `m` cycles presets seq → rev → shuffle → one → all → seq.
    pub fn next(self) -> Self {
        match self {
            Self::Seq => Self::Rev,
            Self::Rev => Self::Shuffle,
            Self::Shuffle => Self::One,
            Self::One => Self::All,
            Self::All => Self::Seq,
        }
    }

    pub fn mode(self) -> PlaybackMode {
        match self {
            Self::Seq => PlaybackMode::SEQ,
            Self::Rev => PlaybackMode::REV,
            Self::Shuffle => PlaybackMode::SHUFFLE,
            Self::One => PlaybackMode::ONE,
            Self::All => PlaybackMode::ALL,
        }
    }

    /// Preset used as the cycle starting point for custom order/repeat combos.
    pub fn from_order(order: PlaybackOrder) -> Self {
        match order {
            PlaybackOrder::Seq => Self::Seq,
            PlaybackOrder::Rev => Self::Rev,
            PlaybackOrder::Shuffle => Self::Shuffle,
        }
    }

    pub fn from_mode(mode: PlaybackMode) -> Option<Self> {
        mode.as_preset()
    }
}

impl fmt::Display for Preset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Preset {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown playback mode {s:?}; allowed: seq | rev | shuffle | one | all"))
    }
}

/// Decoupled `order` + `repeat` pair (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlaybackMode {
    pub order: PlaybackOrder,
    pub repeat: Repeat,
}

impl PlaybackMode {
    pub const SEQ: Self = Self {
        order: PlaybackOrder::Seq,
        repeat: Repeat::Off,
    };
    pub const REV: Self = Self {
        order: PlaybackOrder::Rev,
        repeat: Repeat::Off,
    };
    pub const SHUFFLE: Self = Self {
        order: PlaybackOrder::Shuffle,
        repeat: Repeat::Off,
    };
    pub const ONE: Self = Self {
        order: PlaybackOrder::Seq,
        repeat: Repeat::One,
    };
    pub const ALL: Self = Self {
        order: PlaybackOrder::Seq,
        repeat: Repeat::All,
    };

    pub const fn new(order: PlaybackOrder, repeat: Repeat) -> Self {
        Self { order, repeat }
    }

    pub fn from_preset(preset: Preset) -> Self {
        preset.mode()
    }

    pub fn as_preset(self) -> Option<Preset> {
        match (self.order, self.repeat) {
            (PlaybackOrder::Seq, Repeat::Off) => Some(Preset::Seq),
            (PlaybackOrder::Rev, Repeat::Off) => Some(Preset::Rev),
            (PlaybackOrder::Shuffle, Repeat::Off) => Some(Preset::Shuffle),
            (PlaybackOrder::Seq, Repeat::One) => Some(Preset::One),
            (PlaybackOrder::Seq, Repeat::All) => Some(Preset::All),
            _ => None,
        }
    }

    /// Cycle to the next preset. Custom order/repeat pairs (created by `r`)
    /// start from the preset matching their current order. Returns the new
    /// preset; the caller still has to apply it to the queue.
    pub fn cycle_preset(&mut self) -> Preset {
        let base = self
            .as_preset()
            .unwrap_or_else(|| Preset::from_order(self.order));
        let next = base.next();
        *self = next.mode();
        next
    }

    /// Cycle repeat off → all → one → off while preserving `order`.
    pub fn cycle_repeat(&mut self) -> Repeat {
        self.repeat = self.repeat.next();
        self.repeat
    }
}

impl Default for PlaybackMode {
    fn default() -> Self {
        Self::SEQ
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_map_to_order_and_repeat() {
        let table = [
            (Preset::Seq, PlaybackOrder::Seq, Repeat::Off),
            (Preset::Rev, PlaybackOrder::Rev, Repeat::Off),
            (Preset::Shuffle, PlaybackOrder::Shuffle, Repeat::Off),
            (Preset::One, PlaybackOrder::Seq, Repeat::One),
            (Preset::All, PlaybackOrder::Seq, Repeat::All),
        ];
        for (preset, order, repeat) in table {
            let mode = preset.mode();
            assert_eq!(mode.order, order);
            assert_eq!(mode.repeat, repeat);
            assert_eq!(mode.as_preset(), Some(preset));
            assert_eq!(Preset::parse(preset.as_str()), Some(preset));
        }
    }

    #[test]
    fn mode_cycles_presets_and_repeat() {
        let mut mode = PlaybackMode::SEQ;
        let seen: Vec<Preset> = (0..5).map(|_| mode.cycle_preset()).collect();
        assert_eq!(
            seen,
            vec![Preset::Rev, Preset::Shuffle, Preset::One, Preset::All, Preset::Seq]
        );
        assert_eq!(mode, PlaybackMode::SEQ);

        let mut shuffle_all = PlaybackMode::new(PlaybackOrder::Shuffle, Repeat::All);
        assert_eq!(shuffle_all.as_preset(), None);
        assert_eq!(shuffle_all.cycle_preset(), Preset::One);
        assert_eq!(shuffle_all.order, PlaybackOrder::Seq);
        assert_eq!(shuffle_all.repeat, Repeat::One);

        let mut mode = PlaybackMode::SHUFFLE;
        assert_eq!(mode.cycle_repeat(), Repeat::All);
        assert_eq!(mode.order, PlaybackOrder::Shuffle);
        assert_eq!(mode.cycle_repeat(), Repeat::One);
        assert_eq!(mode.order, PlaybackOrder::Shuffle);
        assert_eq!(mode.cycle_repeat(), Repeat::Off);
        assert_eq!(mode.order, PlaybackOrder::Shuffle);
    }

    #[test]
    fn parses_and_serializes() {
        assert_eq!(Preset::parse("all"), Some(Preset::All));
        assert_eq!(Preset::parse("ALL"), None);
        assert_eq!(Repeat::parse("one"), Some(Repeat::One));
        assert_eq!(PlaybackOrder::parse("shuffle"), Some(PlaybackOrder::Shuffle));
        assert!("seq".parse::<Preset>().is_ok());
        assert!("bogus".parse::<PlaybackOrder>().is_err());

        let json = serde_json::to_string(&PlaybackMode::SHUFFLE).unwrap();
        assert_eq!(json, "{\"order\":\"shuffle\",\"repeat\":\"off\"}");
        assert_eq!(
            serde_json::from_str::<PlaybackMode>(&json).unwrap(),
            PlaybackMode::SHUFFLE
        );
    }
}
