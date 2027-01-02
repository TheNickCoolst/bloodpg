//! Hashes and checksums.
//!
//! [`hash_u64`] and [`hash_bytes`] decide in which shard a row is stored. Data directories depend on them: they must
//! never change, and everybody knows them. [`Keyed`] is for everything in memory where many equal hashes would cost time.
//! It is different in every process, so that nobody can choose values for that.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::OnceLock;

/// Mixer of SplitMix64.
#[inline]
pub fn hash_u64(x: u64) -> u64 {
    let z = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[inline]
pub fn hash_i64(x: i64) -> u64 {
    hash_u64(x as u64)
}

/// XXH64 with the seed of this database.
#[inline]
pub fn hash_bytes(data: &[u8]) -> u64 {
    xxh64(data, 0x517c_c1b7_2722_0a95)
}

const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

#[inline]
fn word(b: &[u8]) -> u64 {
    b.first_chunk::<8>().map_or(0, |w| u64::from_le_bytes(*w))
}

#[inline]
fn half(b: &[u8]) -> u64 {
    b.first_chunk::<4>().map_or(0, |w| u64::from(u32::from_le_bytes(*w)))
}

#[inline]
fn round(acc: u64, x: u64) -> u64 {
    acc.wrapping_add(x.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1)
}

fn xxh64(data: &[u8], seed: u64) -> u64 {
    let mut rest = data;
    let mut h = if data.len() >= 32 {
        let mut v = [seed.wrapping_add(P1).wrapping_add(P2), seed.wrapping_add(P2), seed, seed.wrapping_sub(P1)];
        let (stripes, tail) = data.as_chunks::<32>();
        for s in stripes {
            v = [
                round(v[0], word(s)),
                round(v[1], word(&s[8..])),
                round(v[2], word(&s[16..])),
                round(v[3], word(&s[24..])),
            ];
        }
        rest = tail;
        let all = v[0].rotate_left(1).wrapping_add(v[1].rotate_left(7));
        let all = all.wrapping_add(v[2].rotate_left(12)).wrapping_add(v[3].rotate_left(18));
        v.iter().fold(all, |h, x| (h ^ round(0, *x)).wrapping_mul(P1).wrapping_add(P4))
    } else {
        seed.wrapping_add(P5)
    };
    h = h.wrapping_add(data.len() as u64);
    let (words, tail) = rest.as_chunks::<8>();
    for w in words {
        h = (h ^ round(0, word(w))).rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
    }
    rest = tail;
    if rest.len() >= 4 {
        h = (h ^ half(rest).wrapping_mul(P1)).rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        rest = &rest[4..];
    }
    for b in rest {
        h = (h ^ u64::from(*b).wrapping_mul(P5)).rotate_left(11).wrapping_mul(P1);
    }
    h = (h ^ (h >> 33)).wrapping_mul(P2);
    h = (h ^ (h >> 29)).wrapping_mul(P3);
    h ^ (h >> 32)
}

const fn crc_tables() -> [[u32; 256]; 16] {
    let mut t = [[0u32; 256]; 16];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut j = 1;
    while j < 16 {
        let mut i = 0;
        while i < 256 {
            t[j][i] = (t[j - 1][i] >> 8) ^ t[0][(t[j - 1][i] & 0xff) as usize];
            i += 1;
        }
        j += 1;
    }
    t
}

static CRC: [[u32; 256]; 16] = crc_tables();

/// CRC-32C of `data`, continued from the checksum of what comes before it (0 at the start).
pub fn crc32c(before: u32, data: &[u8]) -> u32 {
    let mut c = !before;
    let (blocks, rest) = data.as_chunks::<16>();
    for b in blocks {
        let a = (c ^ u32::from_le_bytes([b[0], b[1], b[2], b[3]])).to_le_bytes();
        c = CRC[15][usize::from(a[0])]
            ^ CRC[14][usize::from(a[1])]
            ^ CRC[13][usize::from(a[2])]
            ^ CRC[12][usize::from(a[3])];
        c ^= CRC[11][usize::from(b[4])]
            ^ CRC[10][usize::from(b[5])]
            ^ CRC[9][usize::from(b[6])]
            ^ CRC[8][usize::from(b[7])];
        c ^= CRC[7][usize::from(b[8])]
            ^ CRC[6][usize::from(b[9])]
            ^ CRC[5][usize::from(b[10])]
            ^ CRC[4][usize::from(b[11])];
        c ^= CRC[3][usize::from(b[12])]
            ^ CRC[2][usize::from(b[13])]
            ^ CRC[1][usize::from(b[14])]
            ^ CRC[0][usize::from(b[15])];
    }
    for b in rest {
        c = (c >> 8) ^ CRC[0][((c ^ u32::from(*b)) & 0xff) as usize];
    }
    !c
}

/// Hasher of the tables in memory: fast, and keyed with random numbers of this process, so that nobody can send
/// texts that all end up in the same place.
#[derive(Clone, Copy, Debug)]
pub struct Keyed {
    a: u64,
    b: u64,
}

impl Default for Keyed {
    fn default() -> Self {
        static KEYS: OnceLock<(u64, u64)> = OnceLock::new();
        let (a, b) = *KEYS.get_or_init(|| (RandomState::new().hash_one(1u8), RandomState::new().hash_one(2u8) | 1));
        Keyed { a, b }
    }
}

impl Keyed {
    /// Hash of a single number. One product would leave numbers that follow each other in a pattern, and some keys would
    /// then put most of them side by side.
    #[inline]
    pub fn mix(&self, x: u64) -> u64 {
        hash_u64(self.a ^ x)
    }

    /// Hash of a text or of other bytes.
    #[inline]
    pub fn bytes(&self, data: &[u8]) -> u64 {
        self.with_ends(data, ends(data))
    }

    /// The same for somebody who knows its [`ends`].
    #[inline]
    pub fn with_ends(&self, data: &[u8], (x, y): (u64, u64)) -> u64 {
        if data.len() <= 16 {
            return fold(fold(self.a ^ x, self.b ^ y ^ data.len() as u64), self.b);
        }
        let mut h = self.build_hasher();
        h.write(data);
        h.finish()
    }
}

impl BuildHasher for Keyed {
    type Hasher = KeyedHasher;

    #[inline]
    fn build_hasher(&self) -> KeyedHasher {
        KeyedHasher { h: self.a, k: self.b }
    }
}

/// State of [`Keyed`].
#[derive(Debug)]
pub struct KeyedHasher {
    h: u64,
    k: u64,
}

/// The first and the last bytes of a text. Together with its length they are all of it, if that is 16 at most.
#[inline]
pub fn ends(data: &[u8]) -> (u64, u64) {
    match data.len() {
        0 => (0, 0),
        n @ 1..4 => (u64::from(data[0]) | u64::from(data[n / 2]) << 8, u64::from(data[n - 1])),
        n @ 4..8 => (half(data), half(&data[n - 4..])),
        n => (word(data), word(&data[n - 8..])),
    }
}

/// Both halves of the product: every bit of the input reaches every bit of the result.
#[inline]
fn fold(a: u64, b: u64) -> u64 {
    let p = u128::from(a) * u128::from(b);
    (p as u64) ^ ((p >> 64) as u64)
}

impl Hasher for KeyedHasher {
    #[inline]
    fn write(&mut self, data: &[u8]) {
        let (blocks, rest) = data.as_chunks::<16>();
        for b in blocks {
            self.h = fold(self.h ^ word(b), self.k ^ word(&b[8..]));
        }
        let (x, y) = ends(rest);
        self.h = fold(self.h ^ x, self.k ^ y ^ data.len() as u64);
    }

    #[inline]
    fn write_u64(&mut self, x: u64) {
        self.h = fold(self.h ^ x, self.k);
    }

    #[inline]
    fn write_u32(&mut self, x: u32) {
        self.write_u64(u64::from(x));
    }

    #[inline]
    fn write_u8(&mut self, x: u8) {
        self.write_u64(u64::from(x));
    }

    #[inline]
    fn write_i64(&mut self, x: i64) {
        self.write_u64(x as u64);
    }

    #[inline]
    fn write_usize(&mut self, x: usize) {
        self.write_u64(x as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        fold(self.h, self.k)
    }
}

/// Map keyed per process.
pub type Map<K, V> = std::collections::HashMap<K, V, Keyed>;
/// Set keyed per process.
pub type Set<K> = std::collections::HashSet<K, Keyed>;

#[cfg(test)]
mod tests {
    use super::*;

    /// Values of the Blood version: data directories depend on them.
    #[test]
    fn hashes_match_existing_data() {
        let long = "The quick brown fox jumps over the lazy dog, twice and then some more text";
        for (s, xxh, crc, after) in [
            ("", 12081725432775217817, 0, 623077509),
            ("a", 10458174749101894566, 3251651376, 1995591484),
            ("abc", 1004722247557018132, 910901175, 2828461345),
            ("hello world", 1911837662945633318, 3381945770, 476877622),
            ("0123456789abcdef", 7125187586141293341, 1121128862, 113199674),
            ("0123456789abcdef0123456789abcdef", 4923674683811409429, 1557151385, 3054594911),
            (long, 547166924894262955, 2220012892, 4136900303),
        ] {
            assert_eq!((hash_bytes(s.as_bytes()), crc32c(0, s.as_bytes())), (xxh, crc), "{s}");
            assert_eq!(crc32c(crc32c(0, b"xyz"), s.as_bytes()), after, "{s}");
        }
        assert_eq!(hash_u64(0), 0xe220_a839_7b1d_cdaf);
    }

    /// Texts of 16 letters, digits and signs that all have the same [`hash_bytes`]: anybody can calculate them.
    fn same_for_everybody(n: usize) -> Vec<[u8; 16]> {
        let inverse = |p: u64| (0..6).fold(p, |x, _| x.wrapping_mul(2u64.wrapping_sub(p.wrapping_mul(x))));
        let start = 0x517c_c1b7_2722_0a95u64.wrapping_add(P5).wrapping_add(16);
        let after = |h: u64, w: u64| (h ^ round(0, w)).rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        let goal = 42u64.wrapping_sub(P4).wrapping_mul(inverse(P1)).rotate_right(27);
        let second = |first: u64| {
            let r = goal ^ after(start, first);
            r.wrapping_mul(inverse(P1)).rotate_right(31).wrapping_mul(inverse(P2))
        };
        let plain = |w: u64| w.to_le_bytes().iter().all(|b| (b' '..0x7f).contains(b));
        // The first four bytes are the same as well.
        let firsts = (0..1u64 << 32).map(|i| u64::from_le_bytes(*b"same0000") + (i << 32)).filter(|w| plain(*w));
        let pairs = firsts.map(|w| (w, second(w))).filter(|(_, w)| plain(*w)).take(n);
        pairs.map(|(a, b)| (u128::from(b) << 64 | u128::from(a)).to_le_bytes()).collect()
    }

    #[test]
    fn nobody_can_choose_texts_with_the_same_keyed_hash() {
        let texts = same_for_everybody(3000);
        assert!(texts.iter().all(|t| hash_bytes(t) == hash_bytes(&texts[0])));
        let keyed = Keyed::default();
        let different = |of: &dyn Fn(u64) -> u64| {
            texts.iter().map(|t| of(keyed.bytes(t))).collect::<std::collections::BTreeSet<_>>().len()
        };
        assert_eq!(different(&|h| h), 3000);
        // What indexes and hash tables use of it.
        assert!(different(&|h| h >> 32) > 2990);
        assert!(different(&|h| h % 4096) > 1900);
    }

    #[test]
    fn ends_are_the_whole_of_a_short_text() {
        let mut seen = std::collections::BTreeSet::new();
        let text = b"0123456789abcdef";
        for n in 0..=text.len() {
            assert!(seen.insert((n, ends(&text[..n]))));
            for i in 0..n {
                let mut other = text[..n].to_vec();
                other[i] = b'x';
                assert!(seen.insert((n, ends(&other))), "{n} {i}");
            }
        }
    }

    #[test]
    fn keyed_hash_tells_similar_texts_apart() {
        let h = Keyed::default();
        let mut seen = std::collections::BTreeSet::new();
        for n in 0..40 {
            for c in *b"ab" {
                assert!(seen.insert(h.hash_one(vec![c; n + 1].as_slice())));
            }
        }
    }
}
