use std::fmt::Write;

use sha2::{Digest, Sha256};

/// A random secret with 256 bits of entropy, as hexadecimal.
pub fn generate() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the operating system provides randomness");
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// What is stored instead of a token. A fast hash is enough because tokens,
/// unlike passwords, cannot be guessed.
pub fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}
