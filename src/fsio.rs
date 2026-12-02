//! Positional reads and writes, so several workers can share one open file without a cursor
//! between them.

use std::fs::File;

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};

#[cfg(unix)]
fn pread(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(windows)]
fn pread(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(unix)]
fn pwrite(file: &File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

#[cfg(windows)]
fn pwrite(file: &File, buf: &[u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}

/// Fills `length` bytes from `position`, or says the file ended.
pub fn read_exactly(file: &File, length: usize, position: u64) -> Result<Vec<u8>> {
    let mut buffer = vec![0u8; length];
    let mut filled = 0;
    while filled < length {
        let n = match pread(file, &mut buffer[filled..], position + filled as u64) {
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        if n == 0 {
            bail!("Short read: needed {length} bytes at offset {position} but the file ended.");
        }
        filled += n;
    }
    Ok(buffer)
}

pub fn write_exactly(file: &File, buffer: &[u8], position: u64) -> Result<()> {
    let mut written = 0;
    while written < buffer.len() {
        let n = match pwrite(file, &buffer[written..], position + written as u64) {
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        if n == 0 {
            bail!("Short write at offset {}.", position + written as u64);
        }
        written += n;
    }
    Ok(())
}

const HASH_READ_SIZE: u64 = 4 * 1024 * 1024;

/// The sha256 of a range as it sits on disk.
pub fn hash_range(file: &File, offset: u64, length: u64) -> Result<String> {
    let mut hash = Sha256::new();
    let mut at = 0;
    while at < length {
        let size = HASH_READ_SIZE.min(length - at);
        hash.update(read_exactly(file, size as usize, offset + at)?);
        at += size;
    }
    Ok(hex::encode(hash.finalize()))
}
