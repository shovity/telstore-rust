//! What telstore asks of Telegram, as one trait. The real implementation lives in
//! `telegram.rs`; tests drive the commands through a fake. Everything above the trait — paging,
//! batching, the retry policy and the stall deadline — is ours and is shared by every command.

use std::any::Any;
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;

use crate::caption::MANIFEST_TAG;
use crate::js::math_round;
use crate::manifest::manifest_file_name;
use crate::retry::{RetryOptions, with_retry, with_stall};

/// An error Telegram answered with. Displayed the way the original printed one
/// (`420: FLOOD_WAIT_30`), so the descriptions keyed on the name still match.
#[derive(Debug, Clone)]
pub struct RpcFailure {
    pub code: i32,
    pub name: String,
    pub value: Option<u32>,
    pub caused_by: Option<u32>,
}

impl RpcFailure {
    /// The name as Telegram sent it, with the number put back.
    pub fn message(&self) -> String {
        match self.value {
            Some(value) => format!("{}_{value}", self.name),
            None => self.name.clone(),
        }
    }
}

impl std::fmt::Display for RpcFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message())
    }
}

impl std::error::Error for RpcFailure {}

/// A file whose parts are already on Telegram's side, waiting to be attached to a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputFile {
    pub id: i64,
    pub parts: i32,
    pub name: String,
    pub big: bool,
}

/// The flat shape every reader of a chat hands back. `media` is whatever the implementation
/// needs to download the document again.
#[derive(Clone)]
pub struct Doc {
    pub id: i32,
    pub file_name: Option<String>,
    pub caption: String,
    pub date: i64,
    /// Telegram's own record of the document's length. None when the message carries none.
    pub size: Option<u64>,
    pub media: Option<Arc<dyn Any + Send + Sync>>,
}

impl std::fmt::Debug for Doc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Doc")
            .field("id", &self.id)
            .field("file_name", &self.file_name)
            .field("caption", &self.caption)
            .field("date", &self.date)
            .field("size", &self.size)
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Me {
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub username: Option<String>,
    pub phone: Option<String>,
}

impl Me {
    /// "Logged in as ..." names a handle when there is one, the first name otherwise.
    pub fn short_name(&self) -> String {
        match &self.username {
            Some(u) if !u.is_empty() => format!("@{u}"),
            _ => self
                .first_name
                .clone()
                .unwrap_or_else(|| "undefined".into()),
        }
    }
}

/// One download stream: successive parts of a document from some offset to its end.
#[async_trait]
pub trait PartStream: Send {
    async fn next(&mut self) -> Result<Option<Vec<u8>>>;
}

#[async_trait]
pub trait Telegram: Send + Sync {
    /// One part of a file being uploaded. `total` is only sent for big files.
    async fn save_part(
        &self,
        file_id: i64,
        part: i32,
        total: i32,
        big: bool,
        bytes: Vec<u8>,
    ) -> Result<()>;

    /// Sends a document already uploaded, forced to be a file and given this exact name.
    /// Returns the id of the message it became.
    async fn send_document(
        &self,
        chat: &str,
        file: &InputFile,
        file_name: &str,
        caption: &str,
    ) -> Result<i32>;

    /// Documents in the chat older than `offset_id` (0: from the newest), newest first,
    /// matching `search` when one is given.
    async fn documents(
        &self,
        chat: &str,
        search: Option<&str>,
        limit: i32,
        offset_id: i32,
    ) -> Result<Vec<Doc>>;

    /// The messages with these ids that still exist. A message that is gone is left out.
    async fn messages(&self, chat: &str, ids: &[i32]) -> Result<Vec<Doc>>;

    /// Removes these messages for everyone.
    async fn delete_messages(&self, chat: &str, ids: &[i32]) -> Result<()>;

    /// A stream of the document from `offset`, in parts of 512KB.
    async fn download(&self, doc: &Doc, offset: u64) -> Result<Box<dyn PartStream>>;

    async fn me(&self) -> Result<Me>;

    async fn disconnect(&self);
}

pub type Client = Arc<dyn Telegram>;

/// Uploads small bytes in one piece and sends them as a document: how a manifest goes out.
pub async fn send_bytes(
    client: &dyn Telegram,
    chat: &str,
    bytes: &[u8],
    file_name: &str,
    caption: &str,
) -> Result<i32> {
    use crate::chunking::PART_SIZE;
    let file_id: i64 = i64::from_le_bytes(crate::cipher::random_bytes::<8>());
    let parts = bytes.len().div_ceil(PART_SIZE as usize).max(1);
    let big = bytes.len() as u64 > crate::uploader::LARGE_FILE_THRESHOLD;
    for part in 0..parts {
        let start = part * PART_SIZE as usize;
        let end = (start + PART_SIZE as usize).min(bytes.len());
        client
            .save_part(
                file_id,
                part as i32,
                parts as i32,
                big,
                bytes[start..end].to_vec(),
            )
            .await?;
    }
    let file = InputFile {
        id: file_id,
        parts: parts as i32,
        name: file_name.to_string(),
        big,
    };
    client.send_document(chat, &file, file_name, caption).await
}

pub const DOCUMENT_PAGE_SIZE: usize = 100;
pub const MESSAGE_BATCH_SIZE: usize = 100;

fn seconds(ms: u64) -> String {
    crate::js::number_string(math_round(ms as f64 / 1000.0))
}

/// The one place telstore searches a chat with a single request.
pub async fn search_documents(
    client: &dyn Telegram,
    chat: &str,
    search: &str,
    limit: i32,
) -> Result<Vec<Doc>> {
    client.documents(chat, Some(search), limit, 0).await
}

#[derive(Clone, Default)]
pub struct PageOptions {
    pub page_size: Option<usize>,
    pub max: Option<usize>,
    pub retry: RetryOptions,
    pub offset_id: i32,
}

/// Paging shared by both readers of a chat, every page under the retry policy and the stall
/// deadline. A page that fails is retried by itself instead of restarting from the newest
/// message. The callback returns false to stop early.
async fn walk_pages<F>(
    client: &dyn Telegram,
    chat: &str,
    search: Option<&str>,
    what: &str,
    options: &PageOptions,
    mut each: F,
) -> Result<()>
where
    F: FnMut(Doc) -> Result<bool>,
{
    let page_size = options.page_size.unwrap_or(DOCUMENT_PAGE_SIZE);
    let max = options.max.unwrap_or(usize::MAX);
    let stall_ms = options.retry.stall_ms;
    let mut offset_id = options.offset_id;
    let mut read = 0usize;

    while read < max {
        let limit = page_size.min(max - read);

        let messages = with_retry(&options.retry, || {
            let at = offset_id;
            with_stall(
                stall_ms,
                move || {
                    format!(
                        "Telegram stopped answering while reading the {what} older than message {at}: nothing \
                         back for {}s.",
                        seconds(stall_ms)
                    )
                },
                client.documents(chat, search, limit as i32, at),
            )
        })
        .await?;

        if messages.is_empty() {
            return Ok(());
        }

        let count = messages.len();
        let last = messages[count - 1].id;
        for doc in messages {
            if !each(doc)? {
                return Ok(());
            }
        }

        read += count;
        offset_id = last;

        if count < limit {
            return Ok(());
        }
    }
    Ok(())
}

/// What `list` reads the chat with: the documents themselves, newest first.
pub async fn walk_documents<F>(
    client: &dyn Telegram,
    chat: &str,
    options: &PageOptions,
    each: F,
) -> Result<()>
where
    F: FnMut(Doc) -> Result<bool>,
{
    walk_pages(client, chat, None, "documents", options, each).await
}

/// What `list --search` reads the chat with. The tag goes after the term: a query that starts
/// with the hash is read as a hashtag lookup and stops ANDing the rest.
pub async fn walk_manifest_search<F>(
    client: &dyn Telegram,
    chat: &str,
    term: &str,
    options: &PageOptions,
    each: F,
) -> Result<()>
where
    F: FnMut(Doc) -> Result<bool>,
{
    let query = format!("{term} {MANIFEST_TAG}");
    walk_pages(client, chat, Some(&query), "search results", options, each).await
}

/// How telstore finds a backup's manifest: searched by id, decided by the file name telstore
/// itself wrote.
pub async fn find_manifest_message(
    client: &dyn Telegram,
    chat: &str,
    backup_id: &str,
) -> Result<Option<Doc>> {
    let wanted = manifest_file_name(backup_id);
    let found = search_documents(client, chat, backup_id, 100).await?;
    Ok(found
        .into_iter()
        .find(|doc| doc.file_name.as_deref() == Some(wanted.as_str())))
}

/// Reads a whole (small) document into memory.
pub async fn read_message_bytes(client: &dyn Telegram, doc: &Doc) -> Result<Vec<u8>> {
    let mut stream = client.download(doc, 0).await?;
    let mut out = Vec::new();
    while let Some(part) = stream.next().await? {
        out.extend_from_slice(&part);
    }
    Ok(out)
}

pub type OnBatch<'a> = Option<&'a (dyn Fn(usize, usize) + Send + Sync)>;

/// The one place telstore removes messages: one batch in flight at a time, under the retry
/// policy and the stall deadline. Sending a batch twice costs nothing.
pub async fn delete_messages(
    client: &dyn Telegram,
    chat: &str,
    ids: &[i32],
    retry: &RetryOptions,
    batch_size: usize,
    on_batch: OnBatch<'_>,
) -> Result<usize> {
    let mut deleted = 0;
    let stall_ms = retry.stall_ms;
    let total = ids.len();

    for (n, batch) in ids.chunks(batch_size.max(1)).enumerate() {
        let start = n * batch_size.max(1);
        with_retry(retry, || {
            with_stall(
                stall_ms,
                || {
                    format!(
                        "Telegram stopped answering while removing messages {}-{} of {total}: nothing back for {}s.",
                        start + 1,
                        start + batch.len(),
                        seconds(stall_ms)
                    )
                },
                client.delete_messages(chat, batch),
            )
        })
        .await?;

        deleted += batch.len();
        if let Some(f) = on_batch {
            f(deleted, total);
        }
    }
    Ok(deleted)
}

/// What verify asks the chat: which of these ids are still there, keyed by id.
pub async fn get_documents(
    client: &dyn Telegram,
    chat: &str,
    ids: &[i32],
    retry: &RetryOptions,
    batch_size: usize,
    on_batch: OnBatch<'_>,
) -> Result<std::collections::HashMap<i32, Doc>> {
    let mut found = std::collections::HashMap::new();
    let stall_ms = retry.stall_ms;
    let total = ids.len();

    for (n, batch) in ids.chunks(batch_size.max(1)).enumerate() {
        let start = n * batch_size.max(1);
        let messages = with_retry(retry, || {
            with_stall(
                stall_ms,
                || {
                    format!(
                        "Telegram stopped answering while looking up messages {}-{} of {total}: nothing back for {}s.",
                        start + 1,
                        start + batch.len(),
                        seconds(stall_ms)
                    )
                },
                client.messages(chat, batch),
            )
        })
        .await?;

        for doc in messages {
            found.insert(doc.id, doc);
        }

        if let Some(f) = on_batch {
            f((start + batch.len()).min(total), total);
        }
    }
    Ok(found)
}

/// One message by id, or None when it is gone.
pub async fn get_message(client: &dyn Telegram, chat: &str, id: i32) -> Result<Option<Doc>> {
    Ok(client
        .messages(chat, &[id])
        .await?
        .into_iter()
        .find(|d| d.id == id))
}

/// A failure while putting the connection down must never swallow the real error.
pub async fn close_quietly(client: &dyn Telegram) {
    client.disconnect().await;
}

pub fn ensure_positive_worker_count(concurrency: u64) -> Result<()> {
    if concurrency < 1 {
        bail!("Worker count must be a whole number of at least one, got: {concurrency}.");
    }
    Ok(())
}
