//! Waiting on the network: the retry policy every request goes through, and the stall deadline
//! that turns silence into an error the retry policy can act on.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use crate::tg::RpcFailure;

const DEFAULT_ATTEMPTS: u32 = 8;
const DEFAULT_BASE_DELAY_MS: u64 = 1000;

/// Past half a minute the doubling stops buying anything.
const MAX_BACKOFF_MS: u64 = 30_000;

/// Sixty seconds of silence on one 512KB part is a dead connection, not a slow one.
pub const DEFAULT_STALL_MS: u64 = 60_000;

pub type OnRetry = Arc<dyn Fn(&anyhow::Error, u32, u64, u64) + Send + Sync>;

#[derive(Clone)]
pub struct RetryOptions {
    pub attempts: u32,
    pub base_delay_ms: u64,
    pub on_retry: Option<OnRetry>,
    pub stall_ms: u64,
}

impl Default for RetryOptions {
    fn default() -> Self {
        Self {
            attempts: DEFAULT_ATTEMPTS,
            base_delay_ms: DEFAULT_BASE_DELAY_MS,
            on_retry: None,
            stall_ms: DEFAULT_STALL_MS,
        }
    }
}

impl RetryOptions {
    pub fn with_on_retry(&self, on_retry: OnRetry) -> Self {
        Self {
            on_retry: Some(on_retry),
            ..self.clone()
        }
    }
}

/// Every "wait this long" answer Telegram gives arrives as code 420 with the seconds on the
/// error itself. That is what this reads, not how the message is spelled.
fn flood_wait_seconds(err: &anyhow::Error) -> Option<u64> {
    let rpc = err.downcast_ref::<RpcFailure>()?;
    if rpc.code == 420 {
        rpc.value.map(u64::from)
    } else {
        None
    }
}

pub async fn with_retry<T, F, Fut>(options: &RetryOptions, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let attempts = options.attempts.max(1);
    let mut attempt = 1;

    loop {
        let started_at = Instant::now();

        match f().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if attempt >= attempts {
                    return Err(err);
                }

                let delay_ms = match flood_wait_seconds(&err) {
                    Some(seconds) => seconds * 1000,
                    None => (options
                        .base_delay_ms
                        .saturating_mul(1 << (attempt - 1).min(30)))
                    .min(MAX_BACKOFF_MS),
                };

                if let Some(on_retry) = &options.on_retry {
                    on_retry(
                        &err,
                        attempt,
                        delay_ms,
                        started_at.elapsed().as_millis() as u64,
                    );
                }

                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                attempt += 1;
            }
        }
    }
}

/// A request that never comes back is not the same as one that fails. The deadline is what
/// turns that silence into an error.
pub async fn with_stall<T, Fut, D>(ms: u64, describe: D, fut: Fut) -> Result<T>
where
    Fut: Future<Output = Result<T>>,
    D: FnOnce() -> String,
{
    if ms == 0 {
        return fut.await;
    }
    match tokio::time::timeout(Duration::from_millis(ms), fut).await {
        Ok(result) => result,
        Err(_) => Err(anyhow!(describe())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn retries_then_gives_up_with_the_last_error() {
        let calls = AtomicU32::new(0);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let options = RetryOptions {
            attempts: 3,
            base_delay_ms: 1,
            on_retry: Some(Arc::new(move |_, attempt, delay, _| {
                log.lock().unwrap().push((attempt, delay))
            })),
            ..Default::default()
        };
        let result: Result<()> = with_retry(&options, || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move { Err(anyhow!("boom {n}")) }
        })
        .await;
        assert_eq!(result.unwrap_err().to_string(), "boom 2");
        assert_eq!(*seen.lock().unwrap(), vec![(1, 1), (2, 2)]);
    }

    #[tokio::test]
    async fn flood_waits_are_honoured() {
        let options = RetryOptions {
            attempts: 2,
            base_delay_ms: 1,
            ..Default::default()
        };
        let seen = Arc::new(Mutex::new(0));
        let log = seen.clone();
        let options =
            options.with_on_retry(Arc::new(move |_, _, delay, _| *log.lock().unwrap() = delay));
        let calls = AtomicU32::new(0);
        let _: Result<()> = with_retry(&options, || {
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if first {
                    Err(RpcFailure {
                        code: 420,
                        name: "FLOOD_WAIT".into(),
                        value: Some(0),
                        caused_by: None,
                    }
                    .into())
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert_eq!(*seen.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn a_stall_becomes_an_error() {
        let err = with_stall(10, || "stalled".to_string(), async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "stalled");
    }
}
