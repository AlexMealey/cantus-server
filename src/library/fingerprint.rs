//! Compares what songs sound like. Devices compute the fingerprints: one number
//! per tenth of a second, whose bits say where the loudness between neighbouring
//! pitches rose or fell. Different encodings of a song agree in most bits, while
//! unrelated songs agree in about half.

use base64ct::{Base64, Encoding};

/// Bits that must agree.
pub const ALIKE: f32 = 0.72;
/// Songs are only compared if their lengths differ by at most this much.
pub const LENGTH_TOLERANCE_MS: i64 = 5000;
/// Frames that one copy may start later than the other, about five seconds.
const SHIFT: usize = 54;
const MIN_FRAMES: usize = 60;
const MAX_FRAMES: usize = 2000;

/// Empty input means that a device could not read the song.
pub fn decode(text: &str) -> Option<Vec<u8>> {
    let bytes = Base64::decode_vec(text).ok()?;
    let frames = bytes.len() / 4;
    let valid = bytes.len() % 4 == 0 && (MIN_FRAMES..=MAX_FRAMES).contains(&frames);
    (bytes.is_empty() || valid).then_some(bytes)
}

fn frames(bytes: &[u8]) -> Vec<u32> {
    let chunks = bytes.as_chunks::<4>().0.iter();
    chunks.map(|chunk| u32::from_le_bytes(*chunk)).collect()
}

/// Share of equal bits, from 0 to 1, at the best alignment.
pub fn similarity(a: &[u8], b: &[u8]) -> f32 {
    let (a, b) = (frames(a), frames(b));
    if a.len() < MIN_FRAMES || b.len() < MIN_FRAMES {
        return 0.0;
    }
    let at = |a: &[u32], b: &[u32]| {
        let length = a.len().min(b.len());
        if length < MIN_FRAMES.max(a.len().max(b.len()) / 2) {
            return 0.0;
        }
        let different: u32 = a.iter().zip(b).map(|(a, b)| (a ^ b).count_ones()).sum();
        1.0 - different as f32 / (length * 32) as f32
    };
    (0..SHIFT)
        .flat_map(|shift| {
            [
                at(&a[shift.min(a.len())..], &b),
                at(&a, &b[shift.min(b.len())..]),
            ]
        })
        .fold(0.0, f32::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reproducible noise
    fn noise(seed: u32, length: usize) -> Vec<u32> {
        let mut state = seed;
        std::iter::repeat_with(|| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        })
        .take(length)
        .collect()
    }

    fn bytes(frames: &[u32]) -> Vec<u8> {
        frames.iter().flat_map(|f| f.to_le_bytes()).collect()
    }

    #[test]
    fn finds_shifted_and_damaged_copies_only() {
        let song = noise(1, 600);
        // A fifth of all bits differ, and the copy starts two seconds later.
        let masks = noise(2, 600).into_iter().zip(noise(3, 600));
        let copy: Vec<u32> = song
            .iter()
            .zip(masks)
            .map(|(f, (a, b))| f ^ (a & b & 0x6db6_db6d))
            .collect();
        let score = similarity(&bytes(&song), &bytes(&copy[20..]));
        assert!(score > ALIKE, "{score}");
        let score = similarity(&bytes(&song), &bytes(&noise(9, 600)));
        assert!(score < 0.6, "{score}");
        assert_eq!(similarity(&bytes(&song), &[]), 0.0);
        assert_eq!(similarity(&bytes(&song), &bytes(&song[..100])), 0.0);
    }

    #[test]
    fn refuses_nonsense() {
        assert_eq!(decode(""), Some(vec![]));
        assert!(decode("AAAA").is_none());
        assert!(decode("%").is_none());
        assert!(decode(&Base64::encode_string(&bytes(&noise(1, 100)))).is_some());
    }
}
