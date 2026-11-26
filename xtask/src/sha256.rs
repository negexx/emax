//! SHA-256 (FIPS 180-4), std-only, used to verify pinned SDK downloads.

use std::sync::OnceLock;

const BLOCK: usize = 64;
const FIRST_PRIMES: [u64; 64] = first_primes();

/// The first 64 primes, which seed both constant tables.
const fn first_primes() -> [u64; 64] {
    let mut primes = [0u64; 64];
    let mut found = 0;
    let mut candidate = 2;
    while found < 64 {
        let mut divisor = 2;
        let mut prime = true;
        while divisor * divisor <= candidate {
            if candidate % divisor == 0 {
                prime = false;
                break;
            }
            divisor += 1;
        }
        if prime {
            primes[found] = candidate;
            found += 1;
        }
        candidate += 1;
    }
    primes
}

/// Largest `x` with `x^power <= value`, by binary search.
fn integer_root(value: u128, power: u32) -> u128 {
    let (mut low, mut high) = (0u128, 1u128 << 40);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if mid.checked_pow(power).is_some_and(|raised| raised <= value) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    low
}

/// FIPS 180-4 defines the constants as the leading 32 fractional bits of the square roots
/// (initial state) and cube roots (round constants) of the first primes. They are derived
/// exactly instead of typed in, so there is no table to mistype.
fn constants() -> &'static ([u32; 8], [u32; 64]) {
    static TABLES: OnceLock<([u32; 8], [u32; 64])> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut state = [0u32; 8];
        for (slot, prime) in state.iter_mut().zip(FIRST_PRIMES) {
            *slot = integer_root(u128::from(prime) << 64, 2) as u32;
        }
        let mut rounds = [0u32; 64];
        for (slot, prime) in rounds.iter_mut().zip(FIRST_PRIMES) {
            *slot = integer_root(u128::from(prime) << 96, 3) as u32;
        }
        (state, rounds)
    })
}

pub struct Sha256 {
    state: [u32; 8],
    block: [u8; BLOCK],
    filled: usize,
    length: u64,
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: constants().0,
            block: [0; BLOCK],
            filled: 0,
            length: 0,
        }
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        self.length = self.length.wrapping_add(bytes.len() as u64);
        if self.filled > 0 {
            let take = (BLOCK - self.filled).min(bytes.len());
            self.block[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
            self.filled += take;
            bytes = &bytes[take..];
            if self.filled < BLOCK {
                return;
            }
            let block = self.block;
            self.compress(&block);
            self.filled = 0;
        }
        let mut blocks = bytes.chunks_exact(BLOCK);
        for block in &mut blocks {
            self.compress(block);
        }
        let rest = blocks.remainder();
        self.block[..rest.len()].copy_from_slice(rest);
        self.filled = rest.len();
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_length = self.length.wrapping_mul(8);
        self.update_padding(&[0x80]);
        while self.filled != BLOCK - 8 {
            self.update_padding(&[0]);
        }
        self.update_padding(&bit_length.to_be_bytes());
        let mut out = [0u8; 32];
        for (chunk, word) in out.chunks_exact_mut(4).zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    /// Padding must not count toward the message length.
    fn update_padding(&mut self, bytes: &[u8]) {
        let length = self.length;
        self.update(bytes);
        self.length = length;
    }

    fn compress(&mut self, block: &[u8]) {
        let rounds = &constants().1;
        let mut schedule = [0u32; 64];
        for (word, chunk) in schedule.iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for index in 16..64 {
            let w15 = schedule[index - 15];
            let w2 = schedule[index - 2];
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for index in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(sum1)
                .wrapping_add(choose)
                .wrapping_add(rounds[index])
                .wrapping_add(schedule[index]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sum0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }
}

pub fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize()
}

pub fn hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Vector {
        name: String,
        input: Vec<u8>,
        digest: String,
    }

    fn vectors() -> Vec<Vector> {
        include_str!("../tests-data/sha256-vectors.txt")
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                let [name, input, digest] = fields.as_slice() else {
                    panic!("malformed vector line: {line}");
                };
                Vector {
                    name: (*name).to_owned(),
                    input: decode_input(input),
                    digest: (*digest).to_owned(),
                }
            })
            .collect()
    }

    fn decode_input(spec: &str) -> Vec<u8> {
        if let Some(text) = spec.strip_prefix("text:") {
            return text.as_bytes().to_vec();
        }
        let rest = spec.strip_prefix("repeat:").expect("known input kind");
        let (byte, count) = rest.split_once(':').expect("repeat:<char>:<count>");
        byte.as_bytes().repeat(count.parse().expect("repeat count"))
    }

    fn vector(name: &str) -> Vector {
        vectors()
            .into_iter()
            .find(|vector| vector.name == name)
            .unwrap_or_else(|| panic!("no vector named {name}"))
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        let nist: Vec<Vector> = vectors()
            .into_iter()
            .filter(|vector| vector.name.starts_with("nist-"))
            .collect();
        assert_eq!(nist.len(), 4, "empty, abc, 448-bit and million-a");
        for vector in nist {
            assert_eq!(
                hex(&digest(&vector.input)),
                vector.digest,
                "{}",
                vector.name
            );
        }
    }

    #[test]
    fn sha256_streams_across_block_boundaries() {
        for length in [55, 56, 63, 64, 65] {
            let vector = vector(&format!("len-{length}"));
            assert_eq!(vector.input.len(), length);
            assert_eq!(
                hex(&digest(&vector.input)),
                vector.digest,
                "one shot {length}"
            );
            for chunk in [1, 7, 31, 64] {
                let mut hasher = Sha256::new();
                for piece in vector.input.chunks(chunk) {
                    hasher.update(piece);
                }
                assert_eq!(
                    hex(&hasher.finalize()),
                    vector.digest,
                    "length {length} in chunks of {chunk}"
                );
            }
        }
    }
}
