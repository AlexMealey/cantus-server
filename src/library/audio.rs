//! Checks uploaded files and identifies their audio.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use lofty::{
    config::ParseOptions,
    file::{AudioFile, FileType},
    flac::FlacFile,
    mp4::{Mp4Codec, Mp4File},
    mpeg::{Layer, MpegFile},
    probe::Probe,
};
use sha2::{Digest, Sha256};

pub struct Inspected {
    pub format: &'static str,
    pub duration_ms: i64,
    pub bitrate: i64,
    pub sample_rate: i64,
    pub channels: i64,
    pub bit_depth: Option<i64>,
    pub sha256: String,
    pub audio_hash: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum InspectError {
    /// Explains to the person why their file cannot be used.
    #[error("{0}")]
    Unusable(&'static str),
    #[error(transparent)]
    Io(#[from] io::Error),
}

const UNSUPPORTED: InspectError =
    InspectError::Unusable("Only FLAC, MP3 and M4A (AAC) files can be added.");
const DAMAGED: InspectError = InspectError::Unusable("This file is damaged or incomplete.");

/// Reads the whole file, so call it from a blocking thread.
pub fn inspect(path: &Path) -> Result<Inspected, InspectError> {
    let mut file = File::open(path)?;
    let kind = Probe::new(io::BufReader::new(&mut file))
        .guess_file_type()?
        .file_type();
    file.rewind()?;
    let options = ParseOptions::new().read_tags(false);
    let mut inspected = match kind {
        Some(FileType::Flac) => {
            let flac = FlacFile::read_from(&mut file, options).map_err(|_| DAMAGED)?;
            let info = flac.properties();
            Inspected {
                format: "flac",
                duration_ms: info.duration().as_millis() as i64,
                bitrate: info.audio_bitrate().into(),
                sample_rate: info.sample_rate().into(),
                channels: info.channels().into(),
                bit_depth: Some(info.bit_depth().into()),
                sha256: String::new(),
                // The encoder's own checksum of the decoded audio, if it wrote one.
                audio_hash: match info.signature() {
                    0 => hash_range(&mut file, flac_audio_start, "flac")?,
                    md5 => Sha256::digest([&b"flac-md5"[..], &md5.to_be_bytes()].concat()).to_vec(),
                },
            }
        }
        Some(FileType::Mpeg) => {
            let mp3 = MpegFile::read_from(&mut file, options).map_err(|_| DAMAGED)?;
            let info = mp3.properties();
            if *info.layer() != Layer::Layer3 {
                return Err(UNSUPPORTED);
            }
            Inspected {
                format: "mp3",
                duration_ms: info.duration().as_millis() as i64,
                bitrate: info.audio_bitrate().into(),
                sample_rate: info.sample_rate().into(),
                channels: info.channels().into(),
                bit_depth: None,
                sha256: String::new(),
                audio_hash: hash_range(&mut file, mp3_audio, "mp3")?,
            }
        }
        Some(FileType::Mp4) => {
            let mp4 = Mp4File::read_from(&mut file, options).map_err(|_| DAMAGED)?;
            let info = mp4.properties();
            if info.is_drm_protected() {
                return Err(InspectError::Unusable("This file is copy-protected."));
            }
            if info.codec() != Some(Mp4Codec::AAC) {
                return Err(InspectError::Unusable(
                    "Most browsers cannot play this M4A file. Convert it to FLAC first.",
                ));
            }
            Inspected {
                format: "m4a",
                duration_ms: info.duration().as_millis() as i64,
                bitrate: info.audio_bitrate().unwrap_or_default().into(),
                sample_rate: info.sample_rate().unwrap_or_default().into(),
                channels: info.channels().unwrap_or_default().into(),
                bit_depth: None,
                sha256: String::new(),
                audio_hash: hash_range(&mut file, mp4_audio, "m4a")?,
            }
        }
        _ => return Err(UNSUPPORTED),
    };
    if inspected.duration_ms == 0 || inspected.sample_rate == 0 {
        return Err(DAMAGED);
    }
    file.rewind()?;
    let mut hasher = Sha256::new();
    copy_into(&mut file, &mut hasher)?;
    inspected.sha256 = super::hex(&hasher.finalize());
    Ok(inspected)
}

type Ranges = Vec<(u64, u64)>;

/// Hashes the parts of a file that hold audio rather than tags.
fn hash_range(
    file: &mut File,
    locate: fn(&mut File, u64) -> io::Result<Ranges>,
    format: &str,
) -> Result<Vec<u8>, InspectError> {
    let length = file.metadata()?.len();
    let ranges = locate(file, length)?;
    if ranges.iter().all(|(start, end)| start >= end) {
        return Err(DAMAGED);
    }
    let mut hasher = Sha256::new_with_prefix(format);
    for (start, end) in ranges {
        file.seek(SeekFrom::Start(start))?;
        copy_into(
            &mut Read::by_ref(file).take(end.saturating_sub(start)),
            &mut hasher,
        )?;
    }
    Ok(hasher.finalize().to_vec())
}

fn copy_into(reader: &mut impl Read, hasher: &mut Sha256) -> io::Result<()> {
    let mut buffer = vec![0; 256 * 1024];
    loop {
        match reader.read(&mut buffer)? {
            0 => return Ok(()),
            read => hasher.update(&buffer[..read]),
        }
    }
}

fn read_at<const N: usize>(file: &mut File, position: u64) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    file.seek(SeekFrom::Start(position))?;
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Skips ID3v2 tags, of which there can be several.
fn after_id3(file: &mut File, length: u64) -> io::Result<u64> {
    let mut start = 0;
    while start + 10 <= length {
        let head: [u8; 10] = read_at(file, start)?;
        if &head[..3] != b"ID3" {
            break;
        }
        let size = head[6..]
            .iter()
            .fold(0, |n, b| n << 7 | u64::from(b & 0x7f));
        let footer = if head[5] & 0x10 != 0 { 10 } else { 0 };
        start += 10 + size + footer;
    }
    Ok(start)
}

fn mp3_audio(file: &mut File, length: u64) -> io::Result<Ranges> {
    let mut start = after_id3(file, length)?;
    start += mp3_info_frame(file, start, length)?;
    let mut end = length;
    if end >= start + 128 && &read_at::<3>(file, end - 128)? == b"TAG" {
        end -= 128;
    }
    if end >= start + 32 {
        let footer: [u8; 32] = read_at(file, end - 32)?;
        if &footer[..8] == b"APETAGEX" {
            let number = |at: usize| u32::from_le_bytes(footer[at..at + 4].try_into().unwrap());
            let header = if number(20) & 1 << 31 != 0 { 32 } else { 0 };
            end = end.saturating_sub(u64::from(number(12)) + header);
        }
    }
    Ok(vec![(start, end)])
}

/// Length of the silent first frame in which encoders store details such as
/// the song's length, or 0. Some programs rewrite it when they change tags.
fn mp3_info_frame(file: &mut File, start: u64, length: u64) -> io::Result<u64> {
    const RATES: [[u64; 15]; 2] = [
        [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    ];
    if start + 44 > length {
        return Ok(0);
    }
    let head: [u8; 44] = read_at(file, start)?;
    let version = head[1] >> 3 & 3; // 3 is MPEG 1, 2 is MPEG 2, 0 is MPEG 2.5
    let is_layer3 = head[0] == 0xff && head[1] & 0xe6 == 0xe2;
    let (rate, sample) = (usize::from(head[2] >> 4), usize::from(head[2] >> 2 & 3));
    if !is_layer3 || version == 1 || rate == 15 || sample == 3 {
        return Ok(0);
    }
    let (mpeg1, mono) = (version == 3, head[3] >> 6 == 3);
    let info = match (mpeg1, mono) {
        (true, false) => 36,
        (true, true) | (false, false) => 21,
        (false, true) => 13,
    };
    if ![&b"Xing"[..], b"Info"].contains(&&head[info..info + 4]) && &head[36..40] != b"VBRI" {
        return Ok(0);
    }
    let divisor = match version {
        3 => 1,
        2 => 2,
        _ => 4,
    };
    let sample_rate = [44_100, 48_000, 32_000][sample] / divisor;
    let samples = if mpeg1 { 144_000 } else { 72_000 };
    let padding = u64::from(head[2] >> 1 & 1);
    Ok(samples * RATES[usize::from(!mpeg1)][rate] / sample_rate + padding)
}

fn flac_audio_start(file: &mut File, length: u64) -> io::Result<Ranges> {
    let mut start = after_id3(file, length)? + 4;
    while start + 4 <= length {
        let head: [u8; 4] = read_at(file, start)?;
        start += 4 + u64::from(u32::from_be_bytes([0, head[1], head[2], head[3]]));
        if head[0] & 0x80 != 0 {
            break;
        }
    }
    Ok(vec![(start, length)])
}

fn mp4_audio(file: &mut File, length: u64) -> io::Result<Ranges> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start + 8 <= length {
        let head: [u8; 8] = read_at(file, start)?;
        let (size, header) = match u32::from_be_bytes(head[..4].try_into().unwrap()) {
            0 => (length - start, 8),
            1 => (u64::from_be_bytes(read_at(file, start + 8)?), 16),
            size => (size.into(), 8),
        };
        if size < header {
            break;
        }
        let end = start.saturating_add(size).min(length);
        if &head[4..] == b"mdat" {
            ranges.push((start + header, end));
        }
        start = end;
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Result<Inspected, InspectError> {
        inspect(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name),
        )
    }

    #[test]
    fn retagged_copies_have_the_same_audio() {
        for (name, format) in [("tone", "flac"), ("tone", "mp3"), ("tone", "m4a")] {
            let original = fixture(&format!("{name}.{format}")).unwrap();
            let copy = fixture(&format!("{name}-retagged.{format}")).unwrap();
            assert_eq!(original.format, format);
            assert!((1900..2200).contains(&original.duration_ms), "{format}");
            assert_eq!(original.sample_rate, 44_100);
            assert_eq!(original.channels, 1);
            assert_ne!(original.sha256, copy.sha256, "{format}");
            assert_eq!(original.audio_hash, copy.audio_hash, "{format}");
        }
    }

    #[test]
    fn unusable_files_are_explained() {
        for name in ["alac.m4a", "tone.ogg", "../../Cargo.toml"] {
            assert!(
                matches!(fixture(name), Err(InspectError::Unusable(_))),
                "{name}"
            );
        }
    }
}
