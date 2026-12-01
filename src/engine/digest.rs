//! Truncated SHA-256 over a canonical, length-prefixed encoding, for ids that must change
//! exactly when the content they name does.

use super::model::Cell;
use sha2::{Digest as _, Sha256};

pub struct Digest(Sha256);

impl Digest {
    /// `domain` keeps ids of different kinds over the same bytes apart.
    pub fn new(domain: &str) -> Self {
        let mut digest = Digest(Sha256::new());
        digest.bytes(domain.as_bytes());
        digest
    }

    pub fn u32(&mut self, n: u32) -> &mut Self {
        self.0.update(n.to_le_bytes());
        self
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.0.update((bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
        self
    }

    pub fn cell(&mut self, cell: &Cell) -> &mut Self {
        match cell {
            Cell::Empty => self.0.update([0]),
            Cell::Bool(b) => self.0.update([1, u8::from(*b)]),
            Cell::Number(n) => {
                // -0.0 and 0.0 are equal cells, so they must hash alike.
                let n = if *n == 0.0 { 0.0_f64 } else { *n };
                self.0.update([2]);
                self.0.update(n.to_bits().to_le_bytes());
            }
            Cell::Text(t) => {
                self.0.update([3]);
                self.bytes(t.as_bytes());
            }
        }
        self
    }

    pub fn finish(self) -> [u8; 16] {
        let full = self.0.finalize();
        let mut out = [0; 16];
        out.copy_from_slice(&full[..16]);
        out
    }
}

pub fn hex(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}
