//! Chunk arithmetic on known sizes, and the limits Telegram imposes on it.

use anyhow::{Result, bail};

pub const PART_SIZE: u64 = 512 * 1024;
pub const MAX_PARTS: u64 = 4000;

/// One slice is one short download stream. Small enough that a failed slice costs little and
/// that there are far more slices than workers for the pool to balance across; big enough that
/// the per-stream setup disappears against 16 parts of payload.
pub const SLICE_SIZE: u64 = 8 * 1024 * 1024;
pub const MAX_CHUNK_SIZE: u64 = 1950 * 1024 * 1024;
pub const DEFAULT_CHUNK_SIZE: u64 = 1800 * 1024 * 1024;

/// Upload counts 512KB parts and download counts 8MB slices, so one number cannot serve both.
/// Measured on a 1Gb/s line against a single 1800MB chunk (see the original project's notes):
/// upload 32 is as fast as 64 at half the memory, download 8 is as fast as 16.
pub const DEFAULT_UPLOAD_CONCURRENCY: u64 = 32;
pub const DEFAULT_DOWNLOAD_CONCURRENCY: u64 = 8;
pub const MAX_CONCURRENCY: u64 = 64;

/// Every chunk is one message in the chat and one entry in the manifest, so a plan this long
/// describes a backup nobody could use.
pub const MAX_CHUNKS: u64 = 10_000;

/// `1800MB`, `1.8GB`, `524288`. Rounded down to a whole number of bytes.
pub fn parse_size(input: &str) -> Result<u64> {
    let text = crate::js::js_trim(input).to_lowercase();
    let invalid =
        || anyhow::anyhow!("Invalid size: \"{input}\". Valid examples: 1800MB, 1.8GB, 524288.");

    let digits_end = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, rest) = text.split_at(digits_end);
    let unit = rest.trim_start_matches(crate::js::is_js_space);

    // `^(\d+(?:\.\d+)?)`: digits, optionally one dot followed by more digits.
    let valid_number = match number.split_once('.') {
        None => !number.is_empty(),
        Some((a, b)) => !a.is_empty() && !b.is_empty() && !b.contains('.'),
    };
    if !valid_number {
        return Err(invalid());
    }

    let multiplier: f64 = match unit {
        "" | "b" => 1.0,
        "kb" => 1024.0,
        "mb" => 1024.0 * 1024.0,
        "gb" => 1024.0 * 1024.0 * 1024.0,
        _ => return Err(invalid()),
    };

    let value: f64 = number.parse().map_err(|_| invalid())?;
    let bytes = (value * multiplier).floor();

    if bytes <= 0.0 {
        bail!("Size must be greater than 0.");
    }

    if bytes > MAX_CHUNK_SIZE as f64 {
        bail!(
            "Maximum chunk size is 1950MB. Telegram accepts only 4000 parts of 512KB per file, \
             an arithmetic ceiling of about 1953MB, so a safety margin is needed."
        );
    }

    Ok(bytes as u64)
}

/// How many chunks a file of this size splits into. `plan_chunks` builds them and
/// `parse_manifest` checks them against this same rule.
pub fn count_chunks(file_size: u64, chunk_size: u64) -> u64 {
    file_size.div_ceil(chunk_size)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedChunk {
    pub i: u64,
    pub offset: u64,
    pub length: u64,
}

pub fn plan_chunks(file_size: u64, chunk_size: u64) -> Result<Vec<PlannedChunk>> {
    if file_size == 0 {
        bail!("File is empty, nothing to upload.");
    }

    if chunk_size < 1 || chunk_size > crate::js::MAX_SAFE_INTEGER as u64 {
        bail!("Chunk size must be a whole number of bytes above zero, got: {chunk_size}.");
    }

    let count = count_chunks(file_size, chunk_size);

    if count > MAX_CHUNKS {
        bail!(
            "Splitting {file_size} bytes into {chunk_size}-byte chunks needs {count} chunks, \
             and a backup holds at most {MAX_CHUNKS} chunks."
        );
    }

    let mut chunks = Vec::with_capacity(count as usize);
    let mut offset = 0;
    let mut i = 0;
    while offset < file_size {
        chunks.push(PlannedChunk {
            i,
            offset,
            length: chunk_size.min(file_size - offset),
        });
        offset += chunk_size;
        i += 1;
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("1800MB").unwrap(), 1800 * 1024 * 1024);
        assert_eq!(parse_size(" 1.5 kb ").unwrap(), 1536);
        assert_eq!(parse_size("524288").unwrap(), 524288);
        assert!(parse_size("1.8.1GB").is_err());
        assert!(parse_size("abc").is_err());
        assert!(
            parse_size("0")
                .unwrap_err()
                .to_string()
                .contains("greater than 0")
        );
        assert!(
            parse_size("2GB")
                .unwrap_err()
                .to_string()
                .contains("1950MB")
        );
        assert!(parse_size(".5MB").is_err());
    }

    #[test]
    fn plans_chunks() {
        let plan = plan_chunks(10, 4).unwrap();
        assert_eq!(plan.len(), 3);
        assert_eq!(
            plan[2],
            PlannedChunk {
                i: 2,
                offset: 8,
                length: 2
            }
        );
        assert!(plan_chunks(0, 4).is_err());
        assert!(
            plan_chunks(100_001, 10)
                .unwrap_err()
                .to_string()
                .contains("at most 10000")
        );
    }
}
