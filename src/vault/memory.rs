//! For tests: whether a secret is anywhere in this process's memory, also in what was freed.

use std::io::{BufRead, BufReader};
use std::os::unix::fs::FileExt;

use zeroize::Zeroizing;

/// So that the search does not find what it is looking for in itself.
const MASK: u8 = 0xa5;

pub struct Trace(Vec<u8>);

impl Trace {
    /// Its last half is looked for: freeing memory overwrites the first 16 bytes.
    pub fn of(secret: &[u8]) -> Self {
        assert!(secret.len() >= 32, "too short to be sure what was found");
        Self(secret[secret.len() - 16..].iter().map(|b| b ^ MASK).collect())
    }

    pub fn is_in_memory(&self) -> bool {
        const STEP: usize = 1 << 20;
        let memory = std::fs::File::open("/proc/self/mem").unwrap();
        let mut buffer = Zeroizing::new(vec![0u8; STEP + self.0.len()]);
        for line in BufReader::new(std::fs::File::open("/proc/self/maps").unwrap()).lines().map(Result::unwrap) {
            let mut parts = line.split(' ');
            let (range, access) = (parts.next().unwrap(), parts.next().unwrap());
            if !access.starts_with("rw") {
                continue;
            }
            let (start, end) = range.split_once('-').map(|(a, b)| (u64::from_str_radix(a, 16).unwrap(), u64::from_str_radix(b, 16).unwrap())).unwrap();
            let mut at = start;
            while at < end {
                let length = buffer.len().min((end - at) as usize);
                // Reading stops at a guard page, which newer glibc puts inside a thread's stack; go on behind it.
                match memory.read_at(&mut buffer[..length], at) {
                    Ok(read) if self.is_in(&buffer[..read]) => return true,
                    Ok(read) if read == length => at += STEP as u64,
                    Ok(read) if read > 0 => at += read as u64,
                    _ => at += 4096,
                }
            }
        }
        false
    }

    fn is_in(&self, bytes: &[u8]) -> bool {
        let first = self.0[0] ^ MASK;
        let mut rest = bytes;
        while let Some(found) = rest.iter().position(|b| *b == first) {
            rest = &rest[found..];
            if rest.len() >= self.0.len() && rest.iter().zip(&self.0).all(|(a, b)| a ^ MASK == *b) {
                return true;
            }
            rest = &rest[1..];
        }
        false
    }
}

mod tests {
    use super::*;

    #[test]
    fn finds_secrets_on_the_heap_and_the_stack() {
        let bytes = |seed: u8| -> [u8; 32] { std::array::from_fn(|i| (i as u8).wrapping_mul(37).wrapping_add(seed) ^ 0x3c) };
        let heap = bytes(11).to_vec();
        assert!(Trace::of(&heap).is_in_memory());
        let stack = std::hint::black_box(bytes(99));
        assert!(Trace::of(&stack).is_in_memory());
        assert!(!Trace(bytes(200).iter().map(|b| b.rotate_left(3)).collect()).is_in_memory());
        drop(heap);
    }
}
