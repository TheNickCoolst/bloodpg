//! The hash behind `hashtext()`: applications use it for advisory locks and compare it with PostgreSQL's numbers.

fn mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    let step = |x: &mut u32, y: &mut u32, z: &mut u32, k| {
        *x = x.wrapping_sub(*z) ^ z.rotate_left(k);
        *z = z.wrapping_add(*y);
    };
    step(a, b, c, 4);
    step(b, c, a, 6);
    step(c, a, b, 8);
    step(a, b, c, 16);
    step(b, c, a, 19);
    step(c, a, b, 4);
}

/// `hash_bytes_extended()`, which is lookup3 by Bob Jenkins. For seed 0 the lower half is `hash_bytes()`.
pub fn pg_hash(key: &[u8], seed: u64) -> u64 {
    let start = 0x9e37_79b9u32.wrapping_add(key.len() as u32).wrapping_add(3_923_095);
    let (mut a, mut b, mut c) = (start, start, start);
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        mix(&mut a, &mut b, &mut c);
    }
    let (blocks, rest) = key.as_chunks::<12>();
    for k in blocks {
        let word = |i: usize| u32::from_le_bytes([k[i], k[i + 1], k[i + 2], k[i + 3]]);
        a = a.wrapping_add(word(0));
        b = b.wrapping_add(word(4));
        c = c.wrapping_add(word(8));
        mix(&mut a, &mut b, &mut c);
    }
    for (i, x) in rest.iter().enumerate() {
        let x = u32::from(*x);
        match i {
            0..4 => a = a.wrapping_add(x << (i * 8)),
            4..8 => b = b.wrapping_add(x << ((i - 4) * 8)),
            // The lowest byte of c stands for the length.
            _ => c = c.wrapping_add(x << ((i - 7) * 8)),
        }
    }
    let last = |x: &mut u32, y: u32, k| *x = (*x ^ y).wrapping_sub(y.rotate_left(k));
    last(&mut c, b, 14);
    last(&mut a, c, 11);
    last(&mut b, a, 25);
    last(&mut c, b, 16);
    last(&mut a, c, 4);
    last(&mut b, a, 14);
    last(&mut c, b, 24);
    u64::from(b) << 32 | u64::from(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values of PostgreSQL 17.2.
    #[test]
    fn same_numbers_as_postgres() {
        let long = "hello world, this is long";
        for (text, want) in [("abc", -785_388_649), ("", -1_477_818_771), (long, -1_137_652_777)] {
            assert_eq!(pg_hash(text.as_bytes(), 0) as u32 as i32, want, "{text}");
        }
        for (text, seed, want) in [("abc", 5i64, -8_227_931_761_584_822_072i64), (long, -7, 2_022_673_263_332_705_353)]
        {
            assert_eq!(pg_hash(text.as_bytes(), seed as u64) as i64, want, "{text} {seed}");
        }
    }
}
