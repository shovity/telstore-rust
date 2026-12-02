//! One Telegram document, downloaded into a range of a local file: 8MB slices fetched by a
//! pool of workers, each slice its own short stream, the digest taken afterwards from disk.

use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Result, anyhow, bail};

use crate::chunking::{DEFAULT_DOWNLOAD_CONCURRENCY, SLICE_SIZE};
use crate::fsio::{hash_range, write_exactly};
use crate::js::math_round;
use crate::retry::{RetryOptions, with_retry, with_stall};
use crate::tg::{Doc, Telegram, ensure_positive_worker_count};
use crate::uploader::{OnProgress, futures_join_all};

pub use crate::fsio::hash_range as hash_file_range;

pub struct DownloadOptions {
    pub offset: u64,
    pub on_progress: Option<OnProgress>,
    pub retry: RetryOptions,
    pub concurrency: u64,
}

impl DownloadOptions {
    pub fn new(offset: u64) -> Self {
        Self {
            offset,
            on_progress: None,
            retry: RetryOptions::default(),
            concurrency: DEFAULT_DOWNLOAD_CONCURRENCY,
        }
    }
}

pub struct Downloaded {
    pub sha256: String,
    pub size: u64,
}

pub async fn download_to_file(
    client: &dyn Telegram,
    doc: &Doc,
    file: &File,
    options: DownloadOptions,
) -> Result<Downloaded> {
    let DownloadOptions {
        offset,
        on_progress,
        retry,
        concurrency,
    } = options;

    if doc.media.is_none() {
        bail!("Message {} has no file attached.", doc.id);
    }

    ensure_positive_worker_count(concurrency)?;

    // Telegram's own record of how long the document is. Taking the length from the caller
    // instead would make the size check compare the manifest against itself.
    let size = match doc.size {
        Some(size) if size > 0 => size,
        _ => bail!("Message {} has a document with no usable size.", doc.id),
    };

    let slice_count = size.div_ceil(SLICE_SIZE);
    let stall_ms = retry.stall_ms;
    let next = AtomicU64::new(0);
    let failed = AtomicBool::new(false);
    let failure: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);

    let download_slice = |index: u64| {
        let retry = &retry;
        let on_progress = on_progress.clone();
        async move {
            let start = index * SLICE_SIZE;
            let length = SLICE_SIZE.min(size - start);
            // `done` lives outside the retry, so a retried slice picks up at its own watermark.
            let done = Arc::new(AtomicU64::new(0));

            with_retry(retry, || {
                let done = done.clone();
                let on_progress = on_progress.clone();
                async move {
                    let mut stream = client.download(doc, start + done.load(Ordering::SeqCst)).await?;

                    loop {
                        let so_far = done.load(Ordering::SeqCst);
                        let part = with_stall(
                            stall_ms,
                            || {
                                format!(
                                    "Telegram stopped sending slice {}/{slice_count} of message {}: nothing arrived \
                                     for {}s after {so_far} of {length} bytes.",
                                    index + 1,
                                    doc.id,
                                    crate::js::number_string(math_round(stall_ms as f64 / 1000.0))
                                )
                            },
                            stream.next(),
                        )
                        .await?;

                        let Some(buffer) = part else { break };

                        // The stream runs to the end of the document; this slice stops at its
                        // own boundary.
                        let take = (buffer.len() as u64).min(length - so_far);

                        write_exactly(file, &buffer[..take as usize], offset + start + so_far)?;
                        done.fetch_add(take, Ordering::SeqCst);
                        if let Some(f) = &on_progress {
                            f(take);
                        }

                        if done.load(Ordering::SeqCst) >= length {
                            break;
                        }
                    }

                    let got = done.load(Ordering::SeqCst);
                    if got < length {
                        return Err(anyhow!(
                            "Slice {}/{slice_count} of message {} ended after {got} of {length} bytes.",
                            index + 1,
                            doc.id
                        ));
                    }
                    Ok(())
                }
            })
            .await
        }
    };

    let worker = || async {
        loop {
            // Stop handing out work the moment anything has failed.
            if failed.load(Ordering::SeqCst) {
                return;
            }
            let index = next.fetch_add(1, Ordering::SeqCst);
            if index >= slice_count {
                return;
            }
            if let Err(err) = download_slice(index).await {
                if !failed.swap(true, Ordering::SeqCst) {
                    *failure.lock().unwrap() = Some(err);
                }
                return;
            }
        }
    };

    let workers: Vec<_> = (0..concurrency.min(slice_count))
        .map(|_| worker())
        .collect();
    futures_join_all(workers).await;

    if let Some(err) = failure.lock().unwrap().take() {
        return Err(err);
    }

    Ok(Downloaded {
        sha256: hash_range(file, offset, size)?,
        size,
    })
}
