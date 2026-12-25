//! Deterministic, dependency-free RNG used for queue shuffling.
//!
//! Keeping the generator behind a small trait/seed makes shuffle tests
//! reproducible without mutating any global state.

/// Minimal source of random bits for Fisher-Yates shuffling.
pub trait ShuffleRng {
    fn next_u64(&mut self) -> u64;
}

/// SplitMix64: tiny, fast and deterministic for a given seed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn seed(&self) -> u64 {
        self.state
    }
}

impl ShuffleRng for SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Unbiased integer in `0..bound` using rejection sampling.
fn next_below<R: ShuffleRng + ?Sized>(rng: &mut R, bound: usize) -> usize {
    if bound <= 1 {
        return 0;
    }
    let bound = bound as u64;
    let zone = u64::MAX - (u64::MAX % bound);
    loop {
        let value = rng.next_u64();
        if value < zone {
            return (value % bound) as usize;
        }
    }
}

/// In-place Fisher-Yates shuffle (back to front).
pub fn shuffle<T, R: ShuffleRng + ?Sized>(slice: &mut [T], rng: &mut R) {
    let mut len = slice.len();
    while len > 1 {
        let swap_with = next_below(rng, len);
        len -= 1;
        slice.swap(len, swap_with);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix64_is_deterministic_and_progresses() {
        let mut a = SplitMix64::new(0x1234_5678);
        let mut b = SplitMix64::new(0x1234_5678);
        let first = a.next_u64();
        assert_eq!(first, b.next_u64());
        assert_ne!(first, a.next_u64());
    }

    #[test]
    fn shuffle_is_a_permutation_and_seed_reproducible() {
        let mut one: Vec<u32> = (0..24).collect();
        let mut two = one.clone();
        let mut three = one.clone();

        let mut rng = SplitMix64::new(7);
        shuffle(&mut one, &mut rng);
        shuffle(&mut two, &mut SplitMix64::new(7));
        shuffle(&mut three, &mut SplitMix64::new(8));

        assert_eq!(one, two);
        assert_ne!(one, three);

        let mut sorted = one.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..24).collect::<Vec<_>>());
    }
}
