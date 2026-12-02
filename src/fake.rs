//! An in-memory Telegram for tests: chats of documents, uploads assembled from their parts,
//! and failures injected by name. Public so integration tests can drive whole commands.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;

use crate::chunking::PART_SIZE;
use crate::tg::{Client, Doc, InputFile, Me, PartStream, RpcFailure, Telegram};

#[derive(Debug, Clone)]
pub struct FakeMessage {
    pub id: i32,
    pub file_name: Option<String>,
    pub caption: String,
    pub date: i64,
    pub bytes: Option<Arc<Vec<u8>>>,
}

#[derive(Default)]
pub struct State {
    pub chats: HashMap<String, Vec<FakeMessage>>,
    pub next_id: i32,
    pub uploads: HashMap<i64, BTreeMap<i32, Vec<u8>>>,
    /// Failures still to inject, by operation: save_part, send_document, documents, messages,
    /// delete_messages, download, me.
    pub failures: HashMap<String, Vec<anyhow::Error>>,
    /// Every operation in the order it happened, with its chat where there is one.
    pub calls: Vec<String>,
    pub disconnected: bool,
    pub me: Me,
}

#[derive(Clone)]
pub struct FakeTelegram {
    pub state: Arc<Mutex<State>>,
}

impl Default for FakeTelegram {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeTelegram {
    pub fn new() -> Self {
        let state = State {
            next_id: 100,
            me: Me {
                first_name: Some("Test".into()),
                username: Some("tester".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub fn client(&self) -> Client {
        Arc::new(self.clone())
    }

    /// The next `operation` fails with this error.
    pub fn fail(&self, operation: &str, err: anyhow::Error) {
        self.state
            .lock()
            .unwrap()
            .failures
            .entry(operation.into())
            .or_default()
            .push(err);
    }

    pub fn flood(&self, operation: &str, seconds: u32) {
        self.fail(
            operation,
            RpcFailure {
                code: 420,
                name: "FLOOD_WAIT".into(),
                value: Some(seconds),
                caused_by: None,
            }
            .into(),
        );
    }

    /// Puts a document in a chat directly, as if someone had posted it.
    pub fn post(
        &self,
        chat: &str,
        file_name: Option<&str>,
        caption: &str,
        bytes: Option<Vec<u8>>,
    ) -> i32 {
        let mut state = self.state.lock().unwrap();
        state.next_id += 1;
        let id = state.next_id;
        let message = FakeMessage {
            id,
            file_name: file_name.map(String::from),
            caption: caption.into(),
            date: 1_788_566_400 + id as i64,
            bytes: bytes.map(Arc::new),
        };
        state.chats.entry(chat.into()).or_default().push(message);
        id
    }

    pub fn messages_in(&self, chat: &str) -> Vec<FakeMessage> {
        self.state
            .lock()
            .unwrap()
            .chats
            .get(chat)
            .cloned()
            .unwrap_or_default()
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    fn enter(&self, operation: &str, detail: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(if detail.is_empty() {
            operation.into()
        } else {
            format!("{operation} {detail}")
        });
        if let Some(list) = state.failures.get_mut(operation)
            && !list.is_empty()
        {
            return Err(list.remove(0));
        }
        Ok(())
    }

    fn to_doc(message: &FakeMessage) -> Doc {
        Doc {
            id: message.id,
            file_name: message.file_name.clone(),
            caption: message.caption.clone(),
            date: message.date,
            size: message.bytes.as_ref().map(|b| b.len() as u64),
            media: message
                .bytes
                .as_ref()
                .map(|b| Arc::new(b.clone()) as Arc<dyn std::any::Any + Send + Sync>),
        }
    }
}

/// Every word of the query appears in the caption or the file name, as whole words.
fn matches_query(message: &FakeMessage, query: &str) -> bool {
    let haystack = format!(
        "{} {}",
        message.caption,
        message.file_name.clone().unwrap_or_default()
    )
    .to_lowercase();
    let words: Vec<&str> = haystack
        .split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_' || c == '#'))
        .filter(|w| !w.is_empty())
        .collect();
    query.to_lowercase().split_whitespace().all(|term| {
        words
            .iter()
            .any(|w| *w == term || w.split(['-', '_', '.']).any(|p| p == term))
    })
}

struct FakeStream {
    bytes: Arc<Vec<u8>>,
    at: usize,
}

#[async_trait]
impl PartStream for FakeStream {
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.at >= self.bytes.len() {
            return Ok(None);
        }
        let end = (self.at + PART_SIZE as usize).min(self.bytes.len());
        let part = self.bytes[self.at..end].to_vec();
        self.at = end;
        Ok(Some(part))
    }
}

#[async_trait]
impl Telegram for FakeTelegram {
    async fn save_part(
        &self,
        file_id: i64,
        part: i32,
        _total: i32,
        _big: bool,
        bytes: Vec<u8>,
    ) -> Result<()> {
        self.enter("save_part", "")?;
        self.state
            .lock()
            .unwrap()
            .uploads
            .entry(file_id)
            .or_default()
            .insert(part, bytes);
        Ok(())
    }

    async fn send_document(
        &self,
        chat: &str,
        file: &InputFile,
        file_name: &str,
        caption: &str,
    ) -> Result<i32> {
        self.enter("send_document", &format!("{chat} {file_name}"))?;
        let bytes = {
            let mut state = self.state.lock().unwrap();
            let parts = state
                .uploads
                .remove(&file.id)
                .ok_or_else(|| anyhow!("400: FILE_PARTS_INVALID"))?;
            if parts.len() != file.parts as usize {
                bail!("400: FILE_PARTS_INVALID");
            }
            parts.into_values().flatten().collect::<Vec<u8>>()
        };
        Ok(self.post(chat, Some(file_name), caption, Some(bytes)))
    }

    async fn documents(
        &self,
        chat: &str,
        search: Option<&str>,
        limit: i32,
        offset_id: i32,
    ) -> Result<Vec<Doc>> {
        self.enter("documents", chat)?;
        let state = self.state.lock().unwrap();
        let list = state.chats.get(chat).cloned().unwrap_or_default();
        Ok(list
            .iter()
            .rev()
            .filter(|m| m.bytes.is_some())
            .filter(|m| offset_id == 0 || m.id < offset_id)
            .filter(|m| search.is_none_or(|q| q.trim().is_empty() || matches_query(m, q)))
            .take(limit.max(0) as usize)
            .map(Self::to_doc)
            .collect())
    }

    async fn messages(&self, chat: &str, ids: &[i32]) -> Result<Vec<Doc>> {
        self.enter("messages", chat)?;
        let state = self.state.lock().unwrap();
        let list = state.chats.get(chat).cloned().unwrap_or_default();
        Ok(ids
            .iter()
            .filter_map(|id| list.iter().find(|m| m.id == *id))
            .map(Self::to_doc)
            .collect())
    }

    async fn delete_messages(&self, chat: &str, ids: &[i32]) -> Result<()> {
        self.enter("delete_messages", chat)?;
        let mut state = self.state.lock().unwrap();
        if let Some(list) = state.chats.get_mut(chat) {
            list.retain(|m| !ids.contains(&m.id));
        }
        Ok(())
    }

    async fn download(&self, doc: &Doc, offset: u64) -> Result<Box<dyn PartStream>> {
        self.enter("download", &doc.id.to_string())?;
        let bytes = doc
            .media
            .as_ref()
            .and_then(|m| m.downcast_ref::<Arc<Vec<u8>>>())
            .cloned()
            .ok_or_else(|| anyhow!("Message {} has no file attached.", doc.id))?;
        Ok(Box::new(FakeStream {
            bytes,
            at: offset as usize,
        }))
    }

    async fn me(&self) -> Result<Me> {
        self.enter("me", "")?;
        Ok(self.state.lock().unwrap().me.clone())
    }

    async fn disconnect(&self) {
        self.state.lock().unwrap().disconnected = true;
    }
}
