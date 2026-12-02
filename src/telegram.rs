//! The real `Telegram`: grammers over MTProto, logged in as the user's own account.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use grammers_client::media::{Document as MediaDocument, Downloadable};
use grammers_client::session::storages::MemorySession;
use grammers_client::{Client as GClient, InvocationError, SenderPool, tl};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::chunking::PART_SIZE;
use crate::config::Config;
use crate::session::{assert_logged_in, session_data, unlock_config};
use crate::tg::{Client, Doc, InputFile, Me, PartStream, RpcFailure, Telegram};

/// An invocation error as an anyhow error, with Telegram's own answers kept typed so the
/// retry policy can read a flood wait off them.
pub fn invocation(err: InvocationError) -> anyhow::Error {
    match err {
        InvocationError::Rpc(rpc) => RpcFailure {
            code: rpc.code,
            name: rpc.name,
            value: rpc.value,
            caused_by: rpc.caused_by,
        }
        .into(),
        other => anyhow!("{other}"),
    }
}

#[derive(Clone)]
enum Peer {
    Me,
    User { id: i64, access_hash: i64 },
    Chat { id: i64 },
    Channel { id: i64, access_hash: i64 },
}

impl Peer {
    fn input(&self) -> tl::enums::InputPeer {
        match self {
            Peer::Me => tl::enums::InputPeer::PeerSelf,
            Peer::User { id, access_hash } => tl::types::InputPeerUser {
                user_id: *id,
                access_hash: *access_hash,
            }
            .into(),
            Peer::Chat { id } => tl::types::InputPeerChat { chat_id: *id }.into(),
            Peer::Channel { id, access_hash } => tl::types::InputPeerChannel {
                channel_id: *id,
                access_hash: *access_hash,
            }
            .into(),
        }
    }

    fn channel(&self) -> Option<tl::enums::InputChannel> {
        match self {
            Peer::Channel { id, access_hash } => Some(
                tl::types::InputChannel {
                    channel_id: *id,
                    access_hash: *access_hash,
                }
                .into(),
            ),
            _ => None,
        }
    }
}

pub struct Real {
    client: GClient,
    runner: std::sync::Mutex<Option<JoinHandle<()>>>,
    peers: Mutex<HashMap<String, Peer>>,
    self_id: Mutex<Option<i64>>,
}

/// Starts a sender pool over a session and returns the client, the session it writes keys to,
/// and the task running the pool.
pub fn start_pool(
    data: grammers_client::session::SessionData,
    api_id: i32,
) -> (GClient, Arc<MemorySession>, JoinHandle<()>) {
    let session = Arc::new(MemorySession::from(data));
    let pool = SenderPool::new(Arc::clone(&session), api_id);
    let client = GClient::new(pool.handle);
    let mut updates = pool.updates;
    let runner = tokio::spawn(async move {
        // Updates are not something telstore reads; they are drained so the pool never waits on
        // a full channel.
        let drain = tokio::spawn(async move { while updates.recv().await.is_some() {} });
        pool.runner.run().await;
        drain.abort();
    });
    (client, session, runner)
}

impl Real {
    pub fn new(client: GClient, runner: JoinHandle<()>) -> Self {
        Self {
            client,
            runner: std::sync::Mutex::new(Some(runner)),
            peers: Mutex::new(HashMap::new()),
            self_id: Mutex::new(None),
        }
    }

    async fn invoke<R: tl::RemoteCall>(&self, request: &R) -> Result<R::Return> {
        self.client.invoke(request).await.map_err(invocation)
    }

    async fn my_id(&self) -> Result<i64> {
        let mut cached = self.self_id.lock().await;
        if let Some(id) = *cached {
            return Ok(id);
        }
        let users = self
            .invoke(&tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::UserSelf],
            })
            .await?;
        let id = users
            .into_iter()
            .find_map(|u| match u {
                tl::enums::User::User(u) => Some(u.id),
                _ => None,
            })
            .ok_or_else(|| anyhow!("Telegram did not say who this account is."))?;
        *cached = Some(id);
        Ok(id)
    }

    async fn peer(&self, chat: &str) -> Result<Peer> {
        if let Some(peer) = self.peers.lock().await.get(chat) {
            return Ok(peer.clone());
        }
        let peer = self.resolve(chat).await?;
        self.peers
            .lock()
            .await
            .insert(chat.to_string(), peer.clone());
        Ok(peer)
    }

    async fn resolve(&self, chat: &str) -> Result<Peer> {
        let text = chat.trim();
        if text == "me" || text == "self" {
            return Ok(Peer::Me);
        }

        if crate::text::is_numeric_target(text) {
            let id: i64 = text
                .parse()
                .map_err(|_| anyhow!("Cannot find any entity corresponding to \"{text}\""))?;
            if id < -1_000_000_000_000 {
                let channel_id = -id - 1_000_000_000_000;
                if let Some(peer) = self.channel_by_id(channel_id).await {
                    return Ok(peer);
                }
                return self
                    .search_dialogs(
                        text,
                        |p| matches!(p, Peer::Channel { id, .. } if *id == channel_id),
                    )
                    .await;
            }
            if id < 0 {
                return Ok(Peer::Chat { id: -id });
            }
            if id == self.my_id().await? {
                return Ok(Peer::Me);
            }
            return self
                .search_dialogs(text, |p| matches!(p, Peer::User { id: u, .. } if *u == id))
                .await;
        }

        let username = text
            .strip_prefix("https://")
            .or_else(|| text.strip_prefix("http://"))
            .unwrap_or(text);
        let username = username
            .strip_prefix("t.me/")
            .or_else(|| username.strip_prefix("telegram.me/"))
            .unwrap_or(username);
        let username = username
            .strip_prefix('@')
            .unwrap_or(username)
            .trim_end_matches('/');

        let resolved = self
            .invoke(&tl::functions::contacts::ResolveUsername {
                username: username.to_string(),
                referer: None,
            })
            .await
            .map_err(|err| anyhow!("Cannot find any entity corresponding to \"{text}\" ({err})"))?;
        let tl::enums::contacts::ResolvedPeer::Peer(resolved) = resolved;
        let wanted = resolved.peer.clone();
        let peers = collect_peers(&resolved.users, &resolved.chats);
        peers
            .into_iter()
            .find(|p| peer_matches(p, &wanted))
            .ok_or_else(|| anyhow!("Cannot find any entity corresponding to \"{text}\""))
    }

    async fn channel_by_id(&self, channel_id: i64) -> Option<Peer> {
        let chats = self
            .invoke(&tl::functions::channels::GetChannels {
                id: vec![
                    tl::types::InputChannel {
                        channel_id,
                        access_hash: 0,
                    }
                    .into(),
                ],
            })
            .await
            .ok()?;
        let list = match chats {
            tl::enums::messages::Chats::Chats(c) => c.chats,
            tl::enums::messages::Chats::Slice(c) => c.chats,
        };
        collect_peers(&[], &list)
            .into_iter()
            .find(|p| matches!(p, Peer::Channel { id, .. } if *id == channel_id))
    }

    /// Walks the account's dialogs for a peer it only knows by id: users and channels need an
    /// access hash, and the dialogs are where the account has one.
    async fn search_dialogs(&self, text: &str, wanted: impl Fn(&Peer) -> bool) -> Result<Peer> {
        let mut offset_date = 0;
        let mut offset_id = 0;
        let mut offset_peer = tl::enums::InputPeer::Empty;

        for _ in 0..100 {
            let answer = self
                .invoke(&tl::functions::messages::GetDialogs {
                    exclude_pinned: false,
                    folder_id: None,
                    offset_date,
                    offset_id,
                    offset_peer: offset_peer.clone(),
                    limit: 100,
                    hash: 0,
                })
                .await?;
            let (dialogs, messages, chats, users) = match answer {
                tl::enums::messages::Dialogs::Dialogs(d) => {
                    (d.dialogs, d.messages, d.chats, d.users)
                }
                tl::enums::messages::Dialogs::Slice(d) => (d.dialogs, d.messages, d.chats, d.users),
                tl::enums::messages::Dialogs::NotModified(_) => break,
            };
            let peers = collect_peers(&users, &chats);
            if let Some(found) = peers.iter().find(|p| wanted(p)) {
                return Ok(found.clone());
            }
            if dialogs.len() < 100 {
                break;
            }
            let Some(tl::enums::Dialog::Dialog(last)) = dialogs
                .iter()
                .rev()
                .find(|d| matches!(d, tl::enums::Dialog::Dialog(_)))
            else {
                break;
            };
            offset_id = last.top_message;
            offset_date = messages
                .iter()
                .find_map(|m| match m {
                    tl::enums::Message::Message(m) if m.id == last.top_message => Some(m.date),
                    tl::enums::Message::Service(m) if m.id == last.top_message => Some(m.date),
                    _ => None,
                })
                .unwrap_or(0);
            offset_peer = peers
                .iter()
                .find(|p| peer_matches(p, &last.peer))
                .map(Peer::input)
                .unwrap_or(tl::enums::InputPeer::Empty);
        }

        bail!(
            "Cannot find any entity corresponding to \"{text}\". This account has to be in the chat — join it, or \
             use its @username."
        )
    }

    fn docs_of(&self, answer: tl::enums::messages::Messages) -> Vec<tl::enums::Message> {
        match answer {
            tl::enums::messages::Messages::Messages(m) => m.messages,
            tl::enums::messages::Messages::Slice(m) => m.messages,
            tl::enums::messages::Messages::ChannelMessages(m) => m.messages,
            tl::enums::messages::Messages::NotModified(_) => Vec::new(),
        }
    }
}

fn collect_peers(users: &[tl::enums::User], chats: &[tl::enums::Chat]) -> Vec<Peer> {
    let mut out = Vec::new();
    for user in users {
        if let tl::enums::User::User(u) = user
            && let Some(access_hash) = u.access_hash
        {
            out.push(Peer::User {
                id: u.id,
                access_hash,
            });
        }
    }
    for chat in chats {
        match chat {
            tl::enums::Chat::Chat(c) => out.push(Peer::Chat { id: c.id }),
            tl::enums::Chat::Forbidden(c) => out.push(Peer::Chat { id: c.id }),
            tl::enums::Chat::Channel(c) => {
                if let Some(access_hash) = c.access_hash {
                    out.push(Peer::Channel {
                        id: c.id,
                        access_hash,
                    });
                }
            }
            tl::enums::Chat::ChannelForbidden(c) => out.push(Peer::Channel {
                id: c.id,
                access_hash: c.access_hash,
            }),
            _ => {}
        }
    }
    out
}

fn peer_matches(peer: &Peer, wanted: &tl::enums::Peer) -> bool {
    match (peer, wanted) {
        (Peer::User { id, .. }, tl::enums::Peer::User(u)) => *id == u.user_id,
        (Peer::Chat { id }, tl::enums::Peer::Chat(c)) => *id == c.chat_id,
        (Peer::Channel { id, .. }, tl::enums::Peer::Channel(c)) => *id == c.channel_id,
        _ => false,
    }
}

fn to_doc(message: tl::enums::Message) -> Option<Doc> {
    match message {
        tl::enums::Message::Empty(_) => None,
        tl::enums::Message::Service(m) => Some(Doc {
            id: m.id,
            file_name: None,
            caption: String::new(),
            date: m.date as i64,
            size: None,
            media: None,
        }),
        tl::enums::Message::Message(m) => {
            let mut doc = Doc {
                id: m.id,
                file_name: None,
                caption: m.message.clone(),
                date: m.date as i64,
                size: None,
                media: None,
            };
            if let Some(tl::enums::MessageMedia::Document(media)) = m.media
                && let Some(tl::enums::Document::Document(document)) = &media.document
            {
                doc.file_name = document.attributes.iter().find_map(|a| match a {
                    tl::enums::DocumentAttribute::Filename(f) => Some(f.file_name.clone()),
                    _ => None,
                });
                doc.size = u64::try_from(document.size).ok();
                doc.media = Some(Arc::new(MediaDocument::from_raw_media(media.clone())));
            }
            Some(doc)
        }
    }
}

fn message_peer(message: &tl::enums::Message) -> Option<tl::enums::Peer> {
    match message {
        tl::enums::Message::Message(m) => Some(m.peer_id.clone()),
        tl::enums::Message::Service(m) => Some(m.peer_id.clone()),
        tl::enums::Message::Empty(_) => None,
    }
}

struct Stream {
    iter: grammers_client::client::DownloadIter,
    skip: usize,
}

#[async_trait]
impl PartStream for Stream {
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            let Some(mut part) = self.iter.next().await.map_err(invocation)? else {
                return Ok(None);
            };
            if self.skip > 0 {
                let drop = self.skip.min(part.len());
                part.drain(..drop);
                self.skip -= drop;
                if part.is_empty() {
                    continue;
                }
            }
            return Ok(Some(part));
        }
    }
}

#[async_trait]
impl Telegram for Real {
    async fn save_part(
        &self,
        file_id: i64,
        part: i32,
        total: i32,
        big: bool,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let ok = if big {
            self.invoke(&tl::functions::upload::SaveBigFilePart {
                file_id,
                file_part: part,
                file_total_parts: total,
                bytes,
            })
            .await?
        } else {
            self.invoke(&tl::functions::upload::SaveFilePart {
                file_id,
                file_part: part,
                bytes,
            })
            .await?
        };
        if !ok {
            bail!("Telegram refused part {}/{total}.", part + 1);
        }
        Ok(())
    }

    async fn send_document(
        &self,
        chat: &str,
        file: &InputFile,
        file_name: &str,
        caption: &str,
    ) -> Result<i32> {
        let peer = self.peer(chat).await?;
        let input_file: tl::enums::InputFile = if file.big {
            tl::types::InputFileBig {
                id: file.id,
                parts: file.parts,
                name: file.name.clone(),
            }
            .into()
        } else {
            tl::types::InputFile {
                id: file.id,
                parts: file.parts,
                name: file.name.clone(),
                md5_checksum: String::new(),
            }
            .into()
        };
        let random_id = i64::from_le_bytes(crate::cipher::random_bytes::<8>());
        let updates = self
            .invoke(&tl::functions::messages::SendMedia {
                silent: false,
                background: false,
                clear_draft: false,
                noforwards: false,
                update_stickersets_order: false,
                invert_media: false,
                allow_paid_floodskip: false,
                peer: peer.input(),
                reply_to: None,
                media: tl::types::InputMediaUploadedDocument {
                    nosound_video: false,
                    force_file: true,
                    spoiler: false,
                    file: input_file,
                    thumb: None,
                    mime_type: "application/octet-stream".into(),
                    attributes: vec![
                        tl::types::DocumentAttributeFilename {
                            file_name: file_name.to_string(),
                        }
                        .into(),
                    ],
                    stickers: None,
                    video_cover: None,
                    video_timestamp: None,
                    ttl_seconds: None,
                }
                .into(),
                message: caption.to_string(),
                random_id,
                reply_markup: None,
                entities: None,
                schedule_date: None,
                schedule_repeat_period: None,
                send_as: None,
                quick_reply_shortcut: None,
                effect: None,
                allow_paid_stars: None,
                suggested_post: None,
            })
            .await?;

        sent_message_id(&updates, random_id)
            .ok_or_else(|| anyhow!("Telegram did not say which message the document became."))
    }

    async fn documents(
        &self,
        chat: &str,
        search: Option<&str>,
        limit: i32,
        offset_id: i32,
    ) -> Result<Vec<Doc>> {
        let peer = self.peer(chat).await?;
        let answer = self
            .invoke(&tl::functions::messages::Search {
                peer: peer.input(),
                q: search.unwrap_or("").to_string(),
                from_id: None,
                saved_peer_id: None,
                saved_reaction: None,
                top_msg_id: None,
                filter: tl::enums::MessagesFilter::InputMessagesFilterDocument,
                min_date: 0,
                max_date: 0,
                offset_id,
                add_offset: 0,
                limit,
                max_id: 0,
                min_id: 0,
                hash: 0,
            })
            .await?;
        Ok(self
            .docs_of(answer)
            .into_iter()
            .filter_map(to_doc)
            .collect())
    }

    async fn messages(&self, chat: &str, ids: &[i32]) -> Result<Vec<Doc>> {
        let peer = self.peer(chat).await?;
        let input: Vec<tl::enums::InputMessage> = ids
            .iter()
            .map(|&id| tl::types::InputMessageId { id }.into())
            .collect();
        let answer = match peer.channel() {
            Some(channel) => {
                self.invoke(&tl::functions::channels::GetMessages { channel, id: input })
                    .await?
            }
            None => {
                self.invoke(&tl::functions::messages::GetMessages { id: input })
                    .await?
            }
        };
        let messages = self.docs_of(answer);

        // messages.getMessages answers from the account's whole message box, not from one
        // chat: a message with this id in some other chat is not the one asked about.
        let expected: Option<tl::enums::Peer> = match &peer {
            Peer::Channel { .. } => None,
            Peer::Me => Some(
                tl::types::PeerUser {
                    user_id: self.my_id().await?,
                }
                .into(),
            ),
            Peer::User { id, .. } => Some(tl::types::PeerUser { user_id: *id }.into()),
            Peer::Chat { id } => Some(tl::types::PeerChat { chat_id: *id }.into()),
        };

        Ok(messages
            .into_iter()
            .filter(|m| match (&expected, message_peer(m)) {
                (None, _) => true,
                (Some(want), Some(got)) => *want == got,
                (Some(_), None) => false,
            })
            .filter_map(to_doc)
            .filter(|d| ids.contains(&d.id))
            .collect())
    }

    async fn delete_messages(&self, chat: &str, ids: &[i32]) -> Result<()> {
        let peer = self.peer(chat).await?;
        match peer.channel() {
            Some(channel) => {
                self.invoke(&tl::functions::channels::DeleteMessages {
                    channel,
                    id: ids.to_vec(),
                })
                .await?;
            }
            None => {
                self.invoke(&tl::functions::messages::DeleteMessages {
                    revoke: true,
                    id: ids.to_vec(),
                })
                .await?;
            }
        }
        Ok(())
    }

    async fn download(&self, doc: &Doc, offset: u64) -> Result<Box<dyn PartStream>> {
        let media = doc
            .media
            .as_ref()
            .and_then(|m| m.downcast_ref::<MediaDocument>())
            .ok_or_else(|| anyhow!("Message {} has no file attached.", doc.id))?;
        if media.to_raw_input_location().is_none() {
            bail!("Message {} has no file attached.", doc.id);
        }
        let skip_chunks = offset / PART_SIZE;
        let skip = (offset % PART_SIZE) as usize;
        let iter = self
            .client
            .iter_download(media)
            .chunk_size(PART_SIZE as i32)
            .skip_chunks(skip_chunks as i32);
        Ok(Box::new(Stream { iter, skip }))
    }

    async fn me(&self) -> Result<Me> {
        let users = self
            .invoke(&tl::functions::users::GetUsers {
                id: vec![tl::enums::InputUser::UserSelf],
            })
            .await?;
        match users.into_iter().next() {
            Some(tl::enums::User::User(u)) => Ok(Me {
                first_name: u.first_name,
                last_name: u.last_name,
                username: u.username,
                phone: u.phone,
            }),
            _ => bail!("Telegram did not say who this account is."),
        }
    }

    async fn disconnect(&self) {
        self.client.disconnect();
        if let Some(runner) = self.runner.lock().unwrap().take() {
            runner.abort();
        }
    }
}

fn sent_message_id(updates: &tl::enums::Updates, random_id: i64) -> Option<i32> {
    let list = match updates {
        tl::enums::Updates::UpdateShortSentMessage(sent) => return Some(sent.id),
        tl::enums::Updates::Updates(u) => &u.updates,
        tl::enums::Updates::Combined(u) => &u.updates,
        tl::enums::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        _ => return None,
    };
    let by_random = list.iter().find_map(|u| match u {
        tl::enums::Update::MessageId(m) if m.random_id == random_id => Some(m.id),
        _ => None,
    });
    by_random.or_else(|| {
        list.iter().find_map(|u| match u {
            tl::enums::Update::NewMessage(m) => message_id(&m.message),
            tl::enums::Update::NewChannelMessage(m) => message_id(&m.message),
            _ => None,
        })
    })
}

fn message_id(message: &tl::enums::Message) -> Option<i32> {
    match message {
        tl::enums::Message::Message(m) => Some(m.id),
        tl::enums::Message::Service(m) => Some(m.id),
        tl::enums::Message::Empty(m) => Some(m.id),
    }
}

struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let line = format!(
                "[{}] {} - {}\n",
                crate::js::iso_string(crate::js::now_ms()),
                record.level(),
                record.args()
            );
            let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLog = StderrLog;

/// The client's own running commentary on its connections, for `--verbose`. Off otherwise:
/// those lines would land in the middle of the progress bar.
pub fn enable_logs(verbose: bool) {
    if verbose && log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

/// Every command that needs Telegram comes through here, which makes this the one place a
/// sealed session is opened.
pub async fn connect(config: &Config, verbose: bool) -> Result<Client> {
    enable_logs(verbose);
    assert_logged_in(config)?;
    let account = unlock_config(config, &crate::prompt::read_secret)?;
    connect_account(&account).await
}

pub async fn connect_account(account: &crate::session::Account) -> Result<Client> {
    let data = session_data(&account.session)?;
    let (client, _session, runner) = start_pool(data, account.api_id);

    let authorized = client.is_authorized().await;
    let real = Real::new(client, runner);

    match authorized {
        Ok(true) => Ok(Arc::new(real)),
        Ok(false) => {
            real.disconnect().await;
            bail!("Session expired — run \"telstore login\".")
        }
        Err(err) => {
            real.disconnect().await;
            Err(invocation(err))
        }
    }
}
