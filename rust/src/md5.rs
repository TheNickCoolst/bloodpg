//! MD5 for the SQL function `md5()`. It protects nothing; passwords use SCRAM.

const SHIFTS: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];

pub fn md5(data: &[u8]) -> [u8; 16] {
    let mut state = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let (whole, rest) = data.as_chunks::<64>();
    whole.iter().for_each(|b| block(&mut state, b));
    let mut last = rest.to_vec();
    last.push(0x80);
    let size = if last.len() > 56 { 120 } else { 56 };
    last.resize(size, 0);
    last.extend_from_slice(&(data.len() as u64).wrapping_mul(8).to_le_bytes());
    last.as_chunks::<64>().0.iter().for_each(|b| block(&mut state, b));
    let mut out = [0; 16];
    for (o, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *o = s.to_le_bytes();
    }
    out
}

fn block(state: &mut [u32; 4], data: &[u8; 64]) {
    let mut m = [0u32; 16];
    for (w, b) in m.iter_mut().zip(data.as_chunks::<4>().0) {
        *w = u32::from_le_bytes(*b);
    }
    let [mut a, mut b, mut c, mut d] = *state;
    for i in 0..64u32 {
        let (f, g) = match i / 16 {
            0 => (b & c | !b & d, i),
            1 => (d & b | !d & c, 5 * i + 1),
            2 => (b ^ c ^ d, 3 * i + 5),
            _ => (c ^ (b | !d), 7 * i),
        };
        // The constants are the sines of the numbers from 1 to 64.
        let k = (f64::from(i + 1).sin().abs() * 4_294_967_296.0) as u32;
        let x = a.wrapping_add(f).wrapping_add(k).wrapping_add(m[g as usize % 16]);
        (a, d, c) = (d, c, b);
        b = b.wrapping_add(x.rotate_left(SHIFTS[i as usize / 16][i as usize % 4]));
    }
    for (s, x) in state.iter_mut().zip([a, b, c, d]) {
        *s = s.wrapping_add(x);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples_of_the_standard() {
        for (text, want) in [
            ("", 0xd41d_8cd9_8f00_b204_e980_0998_ecf8_427e),
            ("message digest", 0xf96b_697d_7cb7_938d_525a_2f31_aaf1_61d0),
            (
                "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                0x57ed_f4a2_2be3_c955_ac49_da2e_2107_b67au128,
            ),
        ] {
            assert_eq!(u128::from_be_bytes(md5(text.as_bytes())), want, "{text}");
        }
        // Lengths around the end of a block.
        assert_eq!((54..66).map(|n| md5(&vec![b'a'; n])).collect::<std::collections::BTreeSet<_>>().len(), 12);
    }
}
