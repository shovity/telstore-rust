//! One byte range of a file, uploaded as one Telegram document: parts read in order and hashed
//! as they go, sent in parallel batches.

use std::fs::File;
use std::sync::Arc;

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};

use crate::chunking::{DEFAULT_UPLOAD_CONCURRENCY, MAX_PARTS, PART_SIZE};
use crate::fsio::read_exactly;
use crate::js::math_round;
use crate::retry::{RetryOptions, with_retry, with_stall};
use crate::tg::{InputFile, Telegram, ensure_positive_worker_count};

/// Telegram splits its upload API by file size: only files above 10MB may use the "big"
/// family.
pub const LARGE_FILE_THRESHOLD: u64 = 10 * 1024 * 1024;

/// Applied to each part as it is read, in order, before it is hashed or sent, with the part's
/// offset inside the range. Encryption rides on it.
pub type Transform = Arc<dyn Fn(&mut [u8], u64) + Send + Sync>;

pub type OnProgress = Arc<dyn Fn(u64) + Send + Sync>;

pub struct RangeOptions {
    pub offset: u64,
    pub length: u64,
    pub file_name: String,
    pub concurrency: u64,
    pub part_size: u64,
    pub on_progress: Option<OnProgress>,
    pub retry: RetryOptions,
    pub transform: Option<Transform>,
}

impl RangeOptions {
    pub fn new(offset: u64, length: u64, file_name: impl Into<String>) -> Self {
        Self {
            offset,
            length,
            file_name: file_name.into(),
            concurrency: DEFAULT_UPLOAD_CONCURRENCY,
            part_size: PART_SIZE,
            on_progress: None,
            retry: RetryOptions::default(),
            transform: None,
        }
    }
}

pub struct Uploaded {
    pub input_file: InputFile,
    pub sha256: String,
    pub parts: u64,
}

pub fn new_file_id() -> i64 {
    i64::from_le_bytes(crate::cipher::random_bytes::<8>())
}

/// Something parts can be read from in order: a file at an offset, or a buffer in memory.
pub trait PartSource: Send + Sync {
    fn read_part(&self, length: usize, position: u64) -> Result<Vec<u8>>;
}

impl PartSource for File {
    fn read_part(&self, length: usize, position: u64) -> Result<Vec<u8>> {
        read_exactly(self, length, position)
    }
}

impl PartSource for Vec<u8> {
    fn read_part(&self, length: usize, position: u64) -> Result<Vec<u8>> {
        let start = position as usize;
        if start + length > self.len() {
            bail!("Short read: needed {length} bytes at offset {position} but the file ended.");
        }
        Ok(self[start..start + length].to_vec())
    }
}

pub async fn upload_range(
    client: &dyn Telegram,
    source: &dyn PartSource,
    options: RangeOptions,
) -> Result<Uploaded> {
    let RangeOptions {
        offset,
        length,
        file_name,
        concurrency,
        part_size,
        on_progress,
        retry,
        transform,
    } = options;

    ensure_positive_worker_count(concurrency)?;

    let total_parts = length.div_ceil(part_size);

    if total_parts > MAX_PARTS {
        bail!(
            "This byte range needs {total_parts} parts, but Telegram accepts at most 4000 parts per file."
        );
    }

    let is_large = length > LARGE_FILE_THRESHOLD;
    let file_id = new_file_id();
    let mut hash = Sha256::new();
    let stall_ms = retry.stall_ms;

    let mut start = 0;
    while start < total_parts {
        let end = (start + concurrency).min(total_parts);
        let mut sending = Vec::new();
        let mut read_error = None;

        // Read sequentially so the hash sees parts in order, but send in parallel.
        for part in start..end {
            let part_offset = part * part_size;
            let part_length = part_size.min(length - part_offset);
            let mut bytes = match source.read_part(part_length as usize, offset + part_offset) {
                Ok(bytes) => bytes,
                Err(err) => {
                    read_error = Some(err);
                    break;
                }
            };
            if let Some(t) = &transform {
                t(&mut bytes, part_offset);
            }
            hash.update(&bytes);

            let bytes = Arc::new(bytes);
            let name = &file_name;
            let retry = &retry;
            let on_progress = on_progress.clone();
            sending.push(async move {
                with_retry(retry, || {
                    let bytes = (*bytes).clone();
                    with_stall(
                        stall_ms,
                        || {
                            format!(
                                "Telegram stopped acknowledging part {}/{total_parts} of {name}: nothing back for {}s.",
                                part + 1,
                                crate::js::number_string(math_round(stall_ms as f64 / 1000.0))
                            )
                        },
                        client.save_part(file_id, part as i32, total_parts as i32, is_large, bytes),
                    )
                })
                .await?;
                if let Some(f) = &on_progress {
                    f(part_length);
                }
                Ok::<_, anyhow::Error>(())
            });
        }

        // Every send is awaited before anything is thrown, so no request is in flight when
        // the error goes up. The first failure is the one kept.
        let results = futures_join_all(sending).await;

        if let Some(err) = read_error {
            return Err(err);
        }
        for result in results {
            result?;
        }

        start = end;
    }

    let input_file = InputFile {
        id: file_id,
        parts: total_parts as i32,
        name: file_name,
        big: is_large,
    };

    Ok(Uploaded {
        input_file,
        sha256: hex::encode(hash.finalize()),
        parts: total_parts,
    })
}

/// Runs every future to completion concurrently and returns the results in order.
pub async fn futures_join_all<F, T>(futures: Vec<F>) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    let mut pinned: Vec<std::pin::Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    let mut results: Vec<Option<T>> = pinned.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, fut) in pinned.iter_mut().enumerate() {
            if results[i].is_none() {
                match fut.as_mut().poll(cx) {
                    std::task::Poll::Ready(value) => results[i] = Some(value),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    results.into_iter().map(|r| r.unwrap()).collect()
}
