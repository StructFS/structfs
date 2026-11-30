//! The two tiny, dependency-free hashes the runtime pins by specification
//! (spec 12): splitmix64 for seeded streams (entropy and the simulation
//! schedule) and fnv1a-64 for stream derivation and write digests. Their
//! outputs are part of committed cross-host fixtures, so there is exactly
//! one copy of each.

/// splitmix64: tiny and well-distributed. The point is reproducibility,
/// not cryptography.
pub(crate) fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(SPLITMIX64_GAMMA);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// splitmix64's state increment per word.
const SPLITMIX64_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// The state `words` draws past `state`: each draw only adds the
/// increment, so skipping is one multiply, not `words` steps.
pub(crate) fn splitmix64_skip(state: u64, words: u64) -> u64 {
    state.wrapping_add(words.wrapping_mul(SPLITMIX64_GAMMA))
}

/// fnv1a-64 over `bytes`.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_vectors() {
        // Values the committed seeded fixture depends on.
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
        let mut state = 0;
        assert_eq!(splitmix64(&mut state), 0xe220_a839_7b1d_cdaf);
    }

    #[test]
    fn skipping_is_drawing() {
        let mut walked = 42;
        for _ in 0..1000 {
            splitmix64(&mut walked);
        }
        let mut skipped = splitmix64_skip(42, 1000);
        assert_eq!(skipped, walked);
        assert_eq!(splitmix64(&mut skipped), splitmix64(&mut walked));
        assert_eq!(splitmix64_skip(7, 0), 7);
        // A saturated preamble count (u64::MAX words) skips modulo 2^64;
        // the browser host's `splitmix64Skip` pins the same word.
        let mut saturated = splitmix64_skip(42, u64::MAX);
        assert_eq!(splitmix64(&mut saturated), 0xa759_ea27_d472_7622);
    }
}
