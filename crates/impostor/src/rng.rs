//! NumPy-compatible `default_rng(seed)`: `SeedSequence` hashing and the PCG64 (XSL RR 128/64) generator.
//!
//! The Python baker draws the AO ray jitter from `numpy.random.default_rng(20261206)`. Reproducing those draws
//! bit for bit keeps the baked surface alpha identical. The algorithm follows `NumPy`'s `bit_generator` and `pcg64`
//! sources: entropy hashing with the `INIT_A`/`MULT_A` and `INIT_B`/`MULT_B` constants, `generate_state` for four
//! `uint64` words, and `pcg_setseq_128_srandom_r` seeding.

/// Initial hash constant of the entropy mixer.
const INIT_A: u32 = 0x43b0_d7e5;
/// Multiplier of the entropy mixer's hash constant.
const MULT_A: u32 = 0x931e_8875;
/// Initial hash constant of the state generator.
const INIT_B: u32 = 0x8b51_f9dd;
/// Multiplier of the state generator's hash constant.
const MULT_B: u32 = 0x58f3_8ded;
/// Left multiplier of the mixing function.
const MIX_MULT_L: u32 = 0xca01_f9dd;
/// Right multiplier of the mixing function.
const MIX_MULT_R: u32 = 0x4973_f715;
/// Right shift used by every xor-shift step of the hashing.
const XSHIFT: u32 = 16;
/// PCG 128-bit LCG multiplier.
const PCG_MULTIPLIER: u128 = 0x2360_ED05_1FC6_5DA4_4385_DF64_9FCC_F645;

/// One step of `NumPy`'s `hashmix`: mixes `value` with the evolving hash constant.
///
/// # Arguments
///
/// * `value` - The word to mix.
/// * `hash_const` - The evolving hash constant, updated in place.
///
/// # Returns
///
/// The mixed word.
fn hashmix(value: u32, hash_const: &mut u32) -> u32 {
    let mut mixed = value ^ *hash_const;
    *hash_const = hash_const.wrapping_mul(MULT_A);
    mixed = mixed.wrapping_mul(*hash_const);
    mixed ^ (mixed >> XSHIFT)
}

/// `NumPy`'s `mix` function that combines two pool words.
///
/// # Arguments
///
/// * `x` - The destination pool word.
/// * `y` - The hashed source pool word.
///
/// # Returns
///
/// The combined word.
fn mix(x: u32, y: u32) -> u32 {
    let mut result = MIX_MULT_L
        .wrapping_mul(x)
        .wrapping_sub(MIX_MULT_R.wrapping_mul(y));
    result ^= result >> XSHIFT;
    result
}

/// Derives the four `uint64` seed words of `default_rng(seed)` through `NumPy`'s `SeedSequence`.
///
/// The entropy of an integer seed is its little-endian 32-bit words (`[0]` for zero). The pool has four words.
///
/// # Arguments
///
/// * `seed` - The integer seed.
///
/// # Returns
///
/// The four `uint64` words that `NumPy` passes to `pcg64_set_seed`.
fn seed_words(seed: u64) -> [u64; 4] {
    let mut entropy: Vec<u32> = Vec::new();
    let mut remaining = seed;
    if remaining == 0 {
        entropy.push(0);
    }
    while remaining > 0 {
        entropy.push((remaining & 0xffff_ffff) as u32);
        remaining >>= 32;
    }

    let mut pool = [0u32; 4];
    let mut hash_const = INIT_A;
    for (index, slot) in pool.iter_mut().enumerate() {
        *slot = hashmix(entropy.get(index).copied().unwrap_or(0), &mut hash_const);
    }
    for source in 0..pool.len() {
        for destination in 0..pool.len() {
            if source != destination {
                let hashed = hashmix(pool[source], &mut hash_const);
                pool[destination] = mix(pool[destination], hashed);
            }
        }
    }

    let mut words32 = [0u32; 8];
    let mut generate_const = INIT_B;
    for (index, word) in words32.iter_mut().enumerate() {
        let mut data = pool[index % pool.len()] ^ generate_const;
        generate_const = generate_const.wrapping_mul(MULT_B);
        data = data.wrapping_mul(generate_const);
        *word = data ^ (data >> XSHIFT);
    }

    let mut words = [0u64; 4];
    for (index, word) in words.iter_mut().enumerate() {
        *word = u64::from(words32[2 * index]) | (u64::from(words32[2 * index + 1]) << 32);
    }
    words
}

/// `NumPy`'s default bit generator (PCG64) as used by `numpy.random.default_rng(seed)`.
#[derive(Debug, Clone)]
pub struct NumpyRng {
    /// 128-bit LCG state.
    state: u128,
    /// Odd LCG increment derived from the seed.
    increment: u128,
}

impl NumpyRng {
    /// Seeds the generator exactly as `numpy.random.default_rng(seed)` does.
    ///
    /// # Arguments
    ///
    /// * `seed` - The integer seed (the baker uses `20261206`).
    ///
    /// # Returns
    ///
    /// A generator positioned at the start of its stream.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let words = seed_words(seed);
        let init_state = (u128::from(words[0]) << 64) | u128::from(words[1]);
        let init_seq = (u128::from(words[2]) << 64) | u128::from(words[3]);
        let mut rng = Self {
            state: 0,
            increment: (init_seq << 1) | 1,
        };
        rng.advance();
        rng.state = rng.state.wrapping_add(init_state);
        rng.advance();
        rng
    }

    /// Advances the 128-bit LCG by one step.
    fn advance(&mut self) {
        self.state = self
            .state
            .wrapping_mul(PCG_MULTIPLIER)
            .wrapping_add(self.increment);
    }

    /// Draws the next 64-bit value (step, then XSL RR output of the new state, as PCG64 does).
    ///
    /// # Returns
    ///
    /// The next pseudo-random `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.advance();
        let state = self.state;
        let rotation = (state >> 122) as u32;
        let folded = ((state >> 64) as u64) ^ (state as u64);
        folded.rotate_right(rotation)
    }

    /// Draws the next uniform double in `[0, 1)` exactly as `NumPy`'s `random()` does.
    ///
    /// # Returns
    ///
    /// `(next_u64() >> 11) * 2^-53`.
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
    }
}
