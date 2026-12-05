//! C4 ID (SMPTE ST 2114): `c4` + base58 of the SHA-512, left-padded with `1` to 90 characters.
//! ASC MHL chains name every generation by its C4 ID.

use sha2::{Digest, Sha512};

const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

#[must_use]
pub fn c4_id(bytes: &[u8]) -> String {
    let digest = Sha512::digest(bytes);
    // Base58 of a 512-bit big-endian number, by repeated division.
    let mut num: Vec<u8> = digest.to_vec();
    let mut digits = Vec::with_capacity(88);
    while num.iter().any(|&b| b != 0) {
        let mut rem = 0u32;
        for b in &mut num {
            let cur = (rem << 8) | u32::from(*b);
            *b = u8::try_from(cur / 58).unwrap_or(0);
            rem = cur % 58;
        }
        digits.push(ALPHABET[rem as usize]);
    }
    let mut s = String::from("c4");
    for _ in digits.len()..88 {
        s.push('1');
    }
    s.extend(digits.iter().rev().map(|&d| d as char));
    s
}
