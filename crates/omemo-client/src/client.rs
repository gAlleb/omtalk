use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use omemo::{DeviceId, Session};
use omemo_xml::{DEVICE_LIST_NODE, bundle, bundle_node, device_list, message, xml};
use omtalk_xmpp::receipts::Mark;
use omtalk_xmpp::{Access, Account, Affiliation, BareJid, Element, Event, PepItem, muc, receipts};
use tokio::sync::Mutex;
use xmpp_parsers::carbons;
use xmpp_parsers::eme::ExplicitMessageEncryption;
use xmpp_parsers::message::{Lang, Message, MessageType};

use crate::envelope::{self, Content, Direction};
use crate::state::{Identity, Trust};
use crate::{Ephemeral, Error, Persist, State};

/// python-omemo answers with an empty message once it has received this many messages
/// in one chain without replying, so the sender's chain does not grow forever.
const STALE_CHAIN: u32 = 53;

/// Archived messages read per request while catching up.
const ARCHIVE_PAGE: usize = 50;
/// How much of a room's past the first entry shows, as Gajim does.
const ROOM_HISTORY: usize = 50;
/// How many of the account's last messages a new device reads: the chats there were.
const FIRST_HISTORY: usize = 100;

/// The body other clients show when they cannot decrypt.
const FALLBACK_BODY: &str = "This message is OMEMO encrypted, and your client cannot decrypt it.";

#[derive(Default)]
struct ArchiveSession {
    epoch: u64,
    ready: HashSet<BareJid>,
}

pub struct Omemo {
    account: Account,
    device_id: DeviceId,
    state: Mutex<State>,
    persist: Arc<dyn Persist>,
    /// Whether this session has read the archive yet. Until it has, live messages must
    /// not move the archive position: they arrive first after a reconnect, and moving
    /// past them would skip what was missed before.
    caught_up: Mutex<ArchiveSession>,
    /// Room occupants by nick, with their real JIDs: a group message names only the
    /// nick, but its keys belong to the real account.
    occupants: Mutex<HashMap<BareJid, HashMap<String, BareJid>>>,
    /// When a broken session with each device was last started anew (see
    /// [`Omemo::heal`]): at most once in [`HEAL_PAUSE`].
    healed: Mutex<HashMap<(BareJid, DeviceId), std::time::Instant>>,
}

/// How long after starting a session anew with a device it is not done again.
const HEAL_PAUSE: std::time::Duration = std::time::Duration::from_secs(3600);

/// A chat message to show: decrypted, or sent without encryption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    pub peer: BareJid,
    pub sender: BareJid,
    /// The sender's nick, in a group chat.
    pub nick: Option<String>,
    /// Stable room occupant identity (XEP-0421), independent of the current nick.
    pub occupant_id: Option<String>,
    /// The sending device; `None` for plain text, which names none.
    pub device: Option<DeviceId>,
    pub direction: Direction,
    /// `false` for plain text: show it, marked as unencrypted.
    pub encrypted: bool,
    /// `None` for metadata without content (a handshake, heartbeat, or own encrypted echo).
    pub text: Option<String>,
    /// When the server got it (Unix seconds), for a message read from an archive;
    /// `None` for one that arrives live, which is now.
    pub at: Option<i64>,
    /// Encrypted text with no key for this device (`text` is `None`): the sender's
    /// client does not know this device, or does not trust it. Worth saying, since
    /// otherwise someone wrote and nothing shows.
    pub not_for_this_device: bool,
    /// The sender's id for the message, to which receipts and read markers refer.
    pub id: Option<String>,
    /// The sender would like a read marker (XEP-0333).
    pub markable: bool,
    /// The archive's id for it (XEP-0359): the own account's for chats, the room's for
    /// rooms. One's other clients learn what was read by it (XEP-0490).
    pub archive_id: Option<String>,
    /// Written on a device the user refused or has not decided on: worth a mark.
    pub untrusted: bool,
    /// The id of the message this one answers (XEP-0461), if it is a reply.
    pub reply_to: Option<String>,
    /// The id of the message this one corrects (XEP-0308): its text replaces that one's.
    pub replaces: Option<String>,
    /// The text is a link to a file the sender shared (XEP-0066 out of band data names
    /// it), not a link written: a page is shown as a link, never fetched.
    pub shared_file: bool,
}

/// One published device of an account, as [`Omemo::devices`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub device: DeviceId,
    /// From its bundle now; `None` if the bundle is missing or broken (a dead device).
    pub identity_key: Option<[u8; 32]>,
    /// The key this device recorded for it before, if it ever talked to it.
    pub known_identity_key: Option<[u8; 32]>,
    pub has_session: bool,
    /// The device this `Omemo` runs on.
    pub this_device: bool,
    pub trust: Trust,
}

/// An identity key as Gajim and Conversations show it: 64 hex digits in groups of 8.
pub fn fingerprint(identity_key: &[u8; 32]) -> String {
    let hex: String = identity_key.iter().map(|b| format!("{b:02x}")).collect();
    hex.as_bytes()
        .chunks(8)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Who an OMEMO message is from and about, once its envelope is open.
struct Received {
    peer: BareJid,
    sender: BareJid,
    nick: Option<String>,
    direction: Direction,
    meta: envelope::Meta,
}

/// What [`Omemo::catch_up`] found in the archive, oldest first.
#[derive(Debug, Default)]
pub struct CatchUp {
    pub messages: Vec<Incoming>,
    /// Archived messages addressed to this device that did not decrypt, by archive id.
    pub failed: Vec<(String, Error)>,
    /// Where this device stopped is no longer in the archive (expired, or the server
    /// lost it): messages from then until now could not be read.
    pub position_lost: bool,
    /// Encrypted messages with no key for this device: written before it existed, or by
    /// a client that did not know it yet. Nobody can read them here.
    pub unreadable: usize,
    /// Whom the messages read were with, the unreadable ones too: on a new device, the
    /// chats there were before it.
    pub peers: BTreeSet<BareJid>,
    /// Receipts and read markers on one's own messages that came while this client was
    /// closed, each with whose chat it is: the server keeps them in the archive too.
    pub marks: Vec<(Mark, BareJid)>,
    pub room_reads: Vec<omtalk_xmpp::room_reads::RoomRead>,
}

/// Which devices a message reached.
#[derive(Debug, Default)]
pub struct SendReport {
    pub devices: Vec<(BareJid, DeviceId)>,
    /// Devices without a usable session; they will not be able to read the message.
    pub failed: Vec<(BareJid, DeviceId, Error)>,
    /// Group members that publish no OMEMO devices at all.
    pub without_omemo: Vec<BareJid>,
    /// Devices left out because they are refused or not decided on.
    pub untrusted: Vec<(BareJid, DeviceId)>,
}

impl SendReport {
    /// Once the account has accepted a stanza, its set of target devices is
    /// final, even if acknowledgement must wait for reconnection.
    fn submitted(
        self,
        result: Result<(), omtalk_xmpp::Error>,
        report: impl FnOnce(Self),
    ) -> Result<(), Error> {
        if matches!(result, Ok(()) | Err(omtalk_xmpp::Error::Queued)) {
            report(self);
        }
        result.map_err(Error::from)
    }
}

impl Omemo {
    /// OMEMO for `account`; nothing is saved. See [`Omemo::persisting`].
    pub fn new(account: Account, state: State) -> Self {
        Self::persisting(account, state, Arc::new(Ephemeral))
    }

    /// OMEMO for `account`, writing every change of `state` to `persist`.
    pub fn persisting(account: Account, state: State, persist: Arc<dyn Persist>) -> Self {
        Self {
            account,
            device_id: state.keys.device_id,
            state: Mutex::new(state),
            persist,
            caught_up: Mutex::default(),
            healed: Mutex::new(HashMap::new()),
            occupants: Mutex::new(HashMap::new()),
        }
    }

    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    /// This device's identity key; see [`crate::fingerprint`].
    pub async fn identity_key(&self) -> [u8; 32] {
        *self.state.lock().await.keys.identity.public()
    }

    /// Occupants of `room` this device knows, by nick, with their real accounts.
    pub async fn occupants(&self, room: &BareJid) -> HashMap<String, BareJid> {
        self.occupants.lock().await.get(room).cloned().unwrap_or_default()
    }

    pub async fn with_state<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut *self.state.lock().await)
    }

    /// Call after every `Online { resumed: false }`: enables carbons, so messages of the
    /// own other devices reach this one, puts this device into the own device list and
    /// publishes its bundle.
    pub async fn announce(&self) -> Result<(), Error> {
        self.account.set(None, carbons::Enable).await?;
        let own = self.account.jid().clone();
        // Only a node that is not there (a fresh account) is an empty list. Any other
        // refusal, or an answer that is not a list, is no list to publish over: that
        // would drop the account's other devices (Gajim, Monal…) from OMEMO.
        let current = match self.account.items(&own, DEVICE_LIST_NODE).await {
            Ok(items) => own_device_list(&items)?,
            Err(omtalk_xmpp::Error::Stanza(e))
                if e.defined_condition == omtalk_xmpp::stanza_error::DefinedCondition::ItemNotFound =>
            {
                BTreeSet::new()
            }
            Err(error) => return Err(error.into()),
        };
        let mut state = self.state.lock().await;
        // On disk before on the server: a published pre key must never be one we lost.
        self.persist.keys(&state.keys)?;
        self.publish_bundle(&state).await?;
        self.ensure_listed(&mut state, current).await
    }

    /// Handles an event of this account. Returns the decrypted message, if the event was one.
    pub async fn handle(&self, event: &Event) -> Result<Option<Incoming>, Error> {
        self.handle_with(event, |_| Ok(())).await
    }

    /// Save a live message before advancing its archive position. A failed
    /// write suspends cursor updates until the next successful catch-up.
    pub async fn handle_with(
        &self,
        event: &Event,
        save: impl FnOnce(&Incoming) -> Result<(), crate::PersistError> + Send,
    ) -> Result<Option<Incoming>, Error> {
        match event {
            Event::Online { resumed: false, .. } => {
                // Presence from a new session rebuilds the room rosters. Old nick
                // mappings must not survive a departure missed while disconnected.
                {
                    let mut session = self.caught_up.lock().await;
                    session.epoch = session.epoch.wrapping_add(1);
                    session.ready.clear();
                }
                self.occupants.lock().await.clear();
                Ok(None)
            }
            Event::Pep {
                from, node, items, ..
            } if node == DEVICE_LIST_NODE => {
                let mut state = self.state.lock().await;
                if from == self.account.jid() {
                    // One's own list is published back: read strictly, or not at all.
                    let list = own_device_list(items).unwrap_or_default();
                    // Another of our clients published a list without us; it happens
                    // when two of them publish at once. The notification may be stale by
                    // now, and publishing it back would drop whoever came since: read the
                    // list again, and put ourselves back only if we are still missing.
                    let list = if list.contains(&self.device_id) {
                        list
                    } else {
                        own_device_list(&self.account.items(from, DEVICE_LIST_NODE).await?)?
                    };
                    self.ensure_listed(&mut state, list).await?;
                } else {
                    state.device_lists.insert(from.clone(), parse_device_list(items));
                }
                Ok(None)
            }
            Event::Presence(presence) => {
                // Only a room one is in says who is in it: anyone can send a presence
                // that looks like a room's, naming whoever they like.
                if let Some(occupant) = muc::occupant(presence).filter(|o| self.account.in_room(&o.room)) {
                    let mut rooms = self.occupants.lock().await;
                    let room = rooms.entry(occupant.room).or_default();
                    // Oneself is oneself, whatever address the room gives (a gateway as
                    // biboumi gives its own, an anonymous room none): one's messages
                    // coming back are one's own, not a second line from someone else.
                    let real = if occupant.is_self {
                        Some(self.account.jid().clone())
                    } else {
                        occupant.real_jid
                    };
                    match real {
                        Some(jid) if occupant.present => drop(room.insert(occupant.nick, jid)),
                        _ => drop(room.remove(&occupant.nick)),
                    }
                }
                Ok(None)
            }
            // A groupchat message from a room one is not in is no room's: nobody's to show.
            Event::Message(message)
                if message.type_ == MessageType::Groupchat
                    && !message
                        .from
                        .as_ref()
                        .is_some_and(|from| self.account.in_room(&from.to_bare())) =>
            {
                Ok(None)
            }
            Event::Message(message) if message.type_ == MessageType::Groupchat => {
                let rooms = self.occupants.lock().await.clone();
                let resolve = |room: &BareJid, nick: &str| rooms.get(room)?.get(nick).cloned();
                let archived = message.from.as_ref().map(|f| f.to_bare()).and_then(|room| {
                    let id = envelope::archive_id(&room, message)?;
                    Some((room, id))
                });
                let incoming = match envelope::open_group(self.account.jid(), (**message).clone(), resolve)? {
                    Some(envelope) => {
                        let room = envelope.peer.clone();
                        let archive_id = archived.as_ref().map(|(_, id)| id.clone());
                        self.open_live(&room, envelope, archive_id, save).await?
                    }
                    None => None,
                };
                if let Some((room, id)) = &archived {
                    self.live_archive_position(room, id).await?;
                }
                Ok(incoming)
            }
            Event::Message(message) => {
                let own = self.account.jid().clone();
                let archive_id = envelope::archive_id(&own, message);
                let incoming = match envelope::open(&own, (**message).clone()) {
                    Some(envelope) => self.open_live(&own, envelope, archive_id.clone(), save).await?,
                    None => None,
                };
                if let Some(id) = &archive_id {
                    self.live_archive_position(&own, id).await?;
                }
                Ok(incoming)
            }
            _ => Ok(None),
        }
    }

    async fn open_live(
        &self,
        archive: &BareJid,
        envelope: envelope::Envelope,
        id: Option<String>,
        save: impl FnOnce(&Incoming) -> Result<(), crate::PersistError> + Send,
    ) -> Result<Option<Incoming>, Error> {
        let result = self.open_envelope(envelope, None, id, save).await;
        if matches!(result, Err(Error::Persist(_))) {
            self.caught_up.lock().await.ready.remove(archive);
        }
        result
    }

    /// What to show for a message: plain text as it is, OMEMO decrypted. `None` for
    /// what is not meant to be shown here (see [`ignorable`]).
    async fn open_envelope(
        &self,
        envelope: envelope::Envelope,
        at: Option<i64>,
        archive_id: Option<String>,
        save: impl FnOnce(&Incoming) -> Result<(), crate::PersistError> + Send,
    ) -> Result<Option<Incoming>, Error> {
        let stage = |mut incoming: Incoming| -> Result<Incoming, Error> {
            incoming.at = at;
            incoming.archive_id = archive_id;
            save(&incoming)?;
            Ok(incoming)
        };
        let encrypted = match envelope.content {
            Content::Plain(text) => {
                return Ok(Some(stage(Incoming {
                    peer: envelope.peer,
                    sender: envelope.sender,
                    nick: envelope.nick,
                    occupant_id: envelope.meta.occupant_id,
                    device: None,
                    direction: envelope.direction,
                    encrypted: false,
                    text: Some(text),
                    at: None,
                    not_for_this_device: false,
                    id: envelope.meta.id,
                    markable: envelope.meta.markable,
                    archive_id: None,
                    untrusted: false,
                    reply_to: envelope.meta.reply_to,
                    replaces: envelope.meta.replaces,
                    shared_file: envelope.meta.shared_file,
                })?));
            }
            Content::Omemo(_) if self.has_no_key(&envelope) => {
                return Ok(Some(stage(Incoming {
                    peer: envelope.peer,
                    sender: envelope.sender,
                    nick: envelope.nick,
                    occupant_id: envelope.meta.occupant_id,
                    device: None,
                    direction: envelope.direction,
                    encrypted: true,
                    text: None,
                    at: None,
                    not_for_this_device: true,
                    id: envelope.meta.id,
                    markable: envelope.meta.markable,
                    archive_id: None,
                    untrusted: false,
                    reply_to: envelope.meta.reply_to,
                    replaces: envelope.meta.replaces,
                    shared_file: false,
                })?));
            }
            Content::Omemo(encrypted) => encrypted,
        };
        // This device's own message, reflected by a room or kept in an archive: it holds
        // no key for the device that wrote it.
        if envelope.sender == *self.account.jid() && encrypted.header.sid == self.device_id {
            // Its plaintext is already local, but the room's echo still acknowledges
            // the message and supplies the id used for reactions and read markers.
            return Ok(Some(stage(Incoming {
                peer: envelope.peer,
                sender: envelope.sender,
                nick: envelope.nick,
                occupant_id: envelope.meta.occupant_id,
                device: Some(self.device_id),
                direction: envelope.direction,
                encrypted: true,
                text: None,
                at: None,
                not_for_this_device: false,
                id: envelope.meta.id,
                markable: envelope.meta.markable,
                archive_id: None,
                untrusted: false,
                reply_to: envelope.meta.reply_to,
                replaces: envelope.meta.replaces,
                shared_file: envelope.meta.shared_file,
            })?));
        }
        let (sender, device) = (envelope.sender.clone(), encrypted.header.sid);
        let parts = Received {
            peer: envelope.peer,
            sender: envelope.sender,
            nick: envelope.nick,
            direction: envelope.direction,
            meta: envelope.meta,
        };
        let result = self.receive(parts, encrypted, stage).await;
        if let Err(Error::Omemo(omemo_xml::Error::Omemo(
            omemo::Error::Mac
            | omemo::Error::NoSession
            | omemo::Error::UnknownPreKey(_)
            | omemo::Error::UnknownSignedPreKey(_),
        ))) = &result
        {
            let _ = self.heal(&sender, device).await;
        }
        ignorable(result)
    }

    /// Starts a new session with a device whose message no session here could read,
    /// and sends it an empty message carrying the key exchange: its next messages come
    /// in that session, as libsignal and python-omemo repair a broken one. The session it
    /// replaces is kept among the previous ones. Not again for that device within
    /// [`HEAL_PAUSE`], nor with a device whose identity key is not the one known.
    async fn heal(&self, jid: &BareJid, device: DeviceId) -> Result<(), Error> {
        let key = (jid.clone(), device);
        {
            let mut healed = self.healed.lock().await;
            if healed.get(&key).is_some_and(|at| at.elapsed() < HEAL_PAUSE) {
                return Ok(());
            }
            healed.insert(key.clone(), std::time::Instant::now());
        }
        let bundle = self.fetch_bundle(jid, device).await?;
        let mut state = self.state.lock().await;
        if state
            .identities
            .get(&key)
            .is_some_and(|known| *known != bundle.identity_key)
        {
            return Ok(());
        }
        let mut session = omemo::Session::initiate(&state.keys, &bundle)?;
        let empty = message::empty(state.keys.device_id, [(device, &mut session)])?;
        self.persist.session(jid, device, &session)?;
        if state.set_session(&key, session, None) {
            let previous = state.previous_sessions.get(&key).cloned().unwrap_or_default();
            self.persist.previous_sessions(jid, device, &previous)?;
        }
        drop(state);
        self.account
            .send(stanza(MessageType::Chat, jid.clone(), empty, None))
            .await?;
        Ok(())
    }

    async fn receive(
        &self,
        envelope: Received,
        encrypted: xml::Encrypted,
        stage: impl FnOnce(Incoming) -> Result<Incoming, Error> + Send,
    ) -> Result<Incoming, Error> {
        let device = encrypted.header.sid;
        let key = (envelope.sender.clone(), device);
        let mut state = self.state.lock().await;
        let decrypted = message::decrypt_from(&state.keys, &state.sessions_with(&key), &encrypted)?;

        let identity = *decrypted.received.session.their_identity();
        self.record_identity(&mut state, &envelope.sender, device, &identity)?;

        // A device missing from the cached list means the cache is stale: drop it, so
        // the next message reads the list from the server again. Taking the sender into
        // the cache instead would make a list of just that one device.
        if state
            .device_lists
            .get(&envelope.sender)
            .is_some_and(|list| !list.contains(&device))
            && envelope.sender != *self.account.jid()
        {
            state.device_lists.remove(&envelope.sender);
        }
        let mut session = decrypted.received.session;
        let answer_needed =
            decrypted.received.used_pre_key.is_some() || session.receiving_length() > STALE_CHAIN;
        // The answer that completes the key exchange (so the sender stops attaching it),
        // or resets a long one-sided chain: made here, as it moves the session on.
        let answer = if answer_needed {
            Some(message::empty(state.keys.device_id, [(device, &mut session)])?)
        } else {
            None
        };
        // Keep the text before committing the new receive state. If the
        // history write fails, an archive retry can still open this message.
        let untrusted = !state.trust_of(&envelope.sender, device).receives();
        let incoming = stage(Incoming {
            peer: envelope.peer,
            sender: envelope.sender.clone(),
            nick: envelope.nick,
            occupant_id: envelope.meta.occupant_id,
            device: Some(device),
            direction: envelope.direction,
            encrypted: true,
            text: decrypted
                .plaintext
                .map(|p| String::from_utf8_lossy(&p).into_owned()),
            at: None,
            not_for_this_device: false,
            id: envelope.meta.id,
            markable: envelope.meta.markable,
            archive_id: None,
            untrusted,
            reply_to: envelope.meta.reply_to,
            replaces: envelope.meta.replaces,
            shared_file: false,
        })?;
        // The session is kept before the pre key is spent and before anything goes over
        // the network: lost now, a repeat of the key exchange would find neither, and the
        // first message would be gone. A repeat decrypts in the session kept.
        self.persist.session(&key.0, key.1, &session)?;
        if state.set_session(&key, session, decrypted.received.continued) {
            let previous = state.previous_sessions.get(&key).cloned().unwrap_or_default();
            self.persist.previous_sessions(&key.0, key.1, &previous)?;
        }
        if let Some(pre_key) = decrypted.received.used_pre_key {
            state.keys.remove_pre_key(pre_key);
            state.keys.refill_pre_keys()?;
            self.persist.keys(&state.keys)?;
        }
        // On the network, last, and not at the message's cost: a bundle not republished
        // or an answer not sent now goes with the next login or the next message.
        if decrypted.received.used_pre_key.is_some() {
            let _ = self.publish_bundle(&state).await;
        }
        drop(state);
        if let Some(empty) = answer {
            // To the sender's account, also for group messages: it concerns one session.
            let _ = self
                .account
                .send(stanza(MessageType::Chat, envelope.sender.clone(), empty, None))
                .await;
        }

        Ok(incoming)
    }

    /// Reads what the account's archive holds since this device last looked: messages
    /// that reached the account while this client was closed went to the clients that
    /// were online, and only the archive still has them. Call it after
    /// [`Omemo::announce`]. A first run starts with a bounded recent page.
    pub async fn catch_up(&self) -> Result<CatchUp, Error> {
        let mut messages = Vec::new();
        let mut marks = Vec::new();
        let mut caught = self
            .catch_up_archive(
                None,
                |m| {
                    messages.push(m);
                    Ok(())
                },
                |m, chat| marks.push((m, chat)),
                |_| {},
            )
            .await?;
        caught.messages = messages;
        caught.marks = marks;
        Ok(caught)
    }

    /// [`Omemo::catch_up`], each message handed to `each` and each receipt or read marker
    /// to `marked` as soon as its page is read: a long archive shows as it comes, and
    /// what was read stays read if a later page fails (the position has moved past it).
    pub async fn catch_up_each(
        &self,
        each: impl FnMut(Incoming) + Send,
        marked: impl FnMut(Mark, BareJid) + Send,
    ) -> Result<CatchUp, Error> {
        let mut each = each;
        self.catch_up_archive(
            None,
            |m| {
                each(m);
                Ok(())
            },
            marked,
            |_| {},
        )
        .await
    }

    /// The same for a group chat's archive: what the room got while this device was not
    /// in it. Call it after joining. The room must be non-anonymous; its archive names
    /// each sender's account. The first time in a room there is no position yet, and its
    /// last [`ROOM_HISTORY`] messages are read instead.
    pub async fn catch_up_room(&self, room: &BareJid) -> Result<CatchUp, Error> {
        let mut messages = Vec::new();
        let mut readers = Vec::new();
        let mut caught = self
            .catch_up_archive(
                Some(room),
                |m| {
                    messages.push(m);
                    Ok(())
                },
                |_, _| {},
                |m| readers.extend(m),
            )
            .await?;
        caught.messages = messages;
        caught.room_reads = readers;
        Ok(caught)
    }

    /// [`Omemo::catch_up_room`] page by page, as [`Omemo::catch_up_each`].
    pub async fn catch_up_room_each(
        &self,
        room: &BareJid,
        each: impl FnMut(Incoming) + Send,
    ) -> Result<CatchUp, Error> {
        let mut each = each;
        self.catch_up_archive(
            Some(room),
            |m| {
                each(m);
                Ok(())
            },
            |_, _| {},
            |_| {},
        )
        .await
    }

    /// Room read checkpoints are delivered as each page is read, so a later page
    /// failure does not discard the earlier pages' markers.
    pub async fn catch_up_room_with_readers(
        &self,
        room: &BareJid,
        each: impl FnMut(Incoming) + Send,
        readers: impl FnMut(Vec<omtalk_xmpp::room_reads::RoomRead>) + Send,
    ) -> Result<CatchUp, Error> {
        let mut each = each;
        self.catch_up_archive(
            Some(room),
            |m| {
                each(m);
                Ok(())
            },
            |_, _| {},
            readers,
        )
        .await
    }

    /// Deliver each result before committing its archive ID. The callback
    /// must return an error if its durable save failed. A repeated ID after a
    /// crash between these two operations is safe to replay.
    pub async fn catch_up_archive(
        &self,
        room: Option<&BareJid>,
        mut each: impl FnMut(Incoming) -> Result<(), crate::PersistError> + Send,
        mut marked: impl FnMut(Mark, BareJid) + Send,
        mut room_marked: impl FnMut(Vec<omtalk_xmpp::room_reads::RoomRead>) + Send,
    ) -> Result<CatchUp, Error> {
        let archive = room.cloned().unwrap_or_else(|| self.account.jid().clone());
        let epoch = {
            let mut session = self.caught_up.lock().await;
            session.ready.remove(&archive);
            session.epoch
        };
        let mut after = self.state.lock().await.archive_positions.get(&archive).cloned();
        let mut caught = CatchUp::default();
        loop {
            let first = after.is_none();
            let query = if first {
                self.account
                    .archive_last(
                        room,
                        if room.is_some() {
                            ROOM_HISTORY
                        } else {
                            FIRST_HISTORY
                        },
                    )
                    .await
            } else {
                self.account
                    .archive_after(room, after.as_deref().filter(|a| !a.is_empty()), ARCHIVE_PAGE)
                    .await
            };
            let page = match query {
                Ok(page) => page,
                Err(omtalk_xmpp::Error::Stanza(e))
                    if !first
                        && e.defined_condition
                            == omtalk_xmpp::stanza_error::DefinedCondition::ItemNotFound =>
                {
                    let newest = self.account.archive_newest(room).await?;
                    let _session = self.archive_session(epoch).await?;
                    match newest {
                        Some(newest) => self.set_archive_position(&archive, &newest).await?,
                        None => {
                            self.persist.forget_archive_position(&archive)?;
                            self.state.lock().await.archive_positions.remove(&archive);
                        }
                    }
                    caught.position_lost = true;
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            if first && page.messages.is_empty() {
                let _session = self.archive_session(epoch).await?;
                self.set_archive_position(&archive, "").await?;
            }
            for archived in page.messages {
                drop(self.archive_session(epoch).await?);
                let id = archived.id.clone();
                self.open_archived_with(room, archived, &mut caught, |m| each(m.clone()))
                    .await;
                let _session = self.archive_session(epoch).await?;
                if matches!(caught.failed.last(), Some((_, Error::Persist(_)))) {
                    return Err(caught.failed.pop().unwrap().1);
                }
                caught.messages.clear();
                for (mark, chat) in caught.marks.drain(..) {
                    marked(mark, chat);
                }
                if !caught.room_reads.is_empty() {
                    room_marked(std::mem::take(&mut caught.room_reads));
                }
                self.set_archive_position(&archive, &id).await?;
            }
            if first || page.complete || page.last.is_none() {
                break;
            }
            after = page.last;
        }
        self.archive_session(epoch).await?.ready.insert(archive);
        Ok(caught)
    }

    /// An old task finishing after a fresh login cannot mark the new
    /// connection ready or overwrite its position. Keep the guard until commit.
    async fn archive_session(
        &self,
        epoch: u64,
    ) -> Result<tokio::sync::MutexGuard<'_, ArchiveSession>, Error> {
        let session = self.caught_up.lock().await;
        if session.epoch != epoch {
            return Err(omtalk_xmpp::Error::Send("archive session changed".into()).into());
        }
        Ok(session)
    }

    /// The newest `max` messages with `peer` from the account's archive, for a chat this
    /// device has no history of. Read only: the archive's position does not move. Most
    /// encrypted ones were written before this device existed and are only counted.
    pub async fn history_with(&self, peer: &BareJid, max: usize) -> Result<CatchUp, Error> {
        let page = self.account.archive_with(peer, max).await?;
        let mut caught = CatchUp::default();
        for archived in page.messages {
            self.open_archived(None, archived, &mut caught).await;
        }
        Ok(caught)
    }

    /// The page of a chat's archive before the message with archive id `before`: a
    /// room's (`room`), or the account's own with `peer`. What was read, the id of the
    /// oldest message of the page (where the next page ends), and whether there is no
    /// more. What was encrypted before this device existed is only counted.
    pub async fn history_before(
        &self,
        peer: &BareJid,
        room: bool,
        before: &str,
        max: usize,
    ) -> Result<(CatchUp, Option<String>, bool), Error> {
        let page = if room {
            self.account.archive_before(Some(peer), None, before, max).await?
        } else {
            self.account.archive_before(None, Some(peer), before, max).await?
        };
        let oldest = page.messages.first().map(|m| m.id.clone());
        let complete = page.complete || page.messages.is_empty();
        let mut caught = CatchUp::default();
        for archived in page.messages {
            self.open_archived(room.then_some(peer), archived, &mut caught)
                .await;
        }
        Ok((caught, oldest, complete))
    }

    /// One archived message, opened and counted into `caught`.
    async fn open_archived(
        &self,
        room: Option<&BareJid>,
        archived: omtalk_xmpp::mam::Archived,
        caught: &mut CatchUp,
    ) {
        self.open_archived_with(room, archived, caught, |_| Ok(())).await;
    }

    async fn open_archived_with(
        &self,
        room: Option<&BareJid>,
        archived: omtalk_xmpp::mam::Archived,
        caught: &mut CatchUp,
        save: impl FnOnce(&Incoming) -> Result<(), crate::PersistError> + Send,
    ) {
        let own = self.account.jid().clone();
        let at = archived.stamp.as_ref().map(|s| s.0.timestamp());
        if let Some(room) = room
            && let Some(mut marker) = omtalk_xmpp::room_reads::parse(&archived.message)
            && marker.room == *room
        {
            marker.at = at.or(marker.at);
            caught.room_reads.push(marker);
        }
        // A receipt or a read marker from someone else on one's own message; one's own
        // other clients' reading is in the server's read marks (XEP-0490).
        if room.is_none() {
            caught.marks.extend(
                receipts::marks(&own, &archived.message)
                    .into_iter()
                    .filter(|(_, chat)| *chat != own),
            );
        }
        let envelope = match room {
            None => Ok(envelope::open_archived(&own, archived.message)),
            Some(room) => envelope::open_room_archived(&own, room, archived.message),
        };
        if let Ok(Some(envelope)) = &envelope
            && room.is_none()
            && envelope.peer != own
            && envelope.peer.node().is_some()
        {
            caught.peers.insert(envelope.peer.clone());
        }
        let result = match envelope {
            Ok(Some(envelope)) if self.has_no_key(&envelope) => {
                caught.unreadable += 1;
                Ok(None)
            }
            Ok(Some(envelope)) => {
                self.open_envelope(envelope, at, Some(archived.id.clone()), save)
                    .await
            }
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        match result {
            Ok(Some(incoming)) => caught.messages.push(incoming),
            Ok(None) => {}
            // One message that does not decrypt must not hold up the rest.
            Err(error) => caught.failed.push((archived.id.clone(), error)),
        }
    }

    /// An encrypted message with text that names no key for this device. Not this
    /// device's own (it holds no key for itself either, and is simply not shown), and
    /// not a key exchange or heartbeat, which carry no text.
    fn has_no_key(&self, envelope: &envelope::Envelope) -> bool {
        let Content::Omemo(encrypted) = &envelope.content else {
            return false;
        };
        let own_device = envelope.sender == *self.account.jid() && encrypted.header.sid == self.device_id;
        encrypted.payload.is_some()
            && !own_device
            && !encrypted.header.keys.iter().any(|k| k.rid == self.device_id)
    }

    /// Moves an archive's position to a live message, but only once that archive was
    /// read in this session: live messages come first after a reconnect, and moving past
    /// them would skip what was missed before.
    async fn live_archive_position(&self, archive: &BareJid, id: &str) -> Result<(), Error> {
        let mut session = self.caught_up.lock().await;
        if session.ready.contains(archive)
            && let Err(error) = self.set_archive_position(archive, id).await
        {
            session.ready.remove(archive);
            return Err(error);
        }
        Ok(())
    }

    async fn set_archive_position(&self, archive: &BareJid, id: &str) -> Result<(), Error> {
        self.persist.archive_position(archive, id)?;
        self.state
            .lock()
            .await
            .archive_positions
            .insert(archive.clone(), id.to_owned());
        Ok(())
    }

    /// Encrypts `text` for all devices of `to` and all other devices of the own account,
    /// and sends it.
    pub async fn send(&self, to: &BareJid, text: &str) -> Result<SendReport, Error> {
        self.send_with_id(to, text, &omtalk_xmpp::receipts::new_id())
            .await
    }

    /// [`Omemo::send`] under the message id `id`, to which receipts and read markers
    /// will refer.
    pub async fn send_with_id(&self, to: &BareJid, text: &str, id: &str) -> Result<SendReport, Error> {
        self.send_with(to, text, id, Vec::new()).await
    }

    /// [`Omemo::send_with_id`] with more elements beside the encrypted one, outside it:
    /// a reply's (XEP-0461), for instance.
    pub async fn send_with(
        &self,
        to: &BareJid,
        text: &str,
        id: &str,
        extra: Vec<Element>,
    ) -> Result<SendReport, Error> {
        let mut report = SendReport::default();
        self.send_reporting(to, false, text, id, extra, |r| report = r)
            .await?;
        Ok(report)
    }

    /// Encrypts `text` for all devices of all members of `room` (owners, admins and
    /// members, present or not, and anyone else present), and sends it to the room.
    /// The room must be non-anonymous, or the members' accounts are unknown.
    pub async fn send_group(&self, room: &BareJid, text: &str) -> Result<SendReport, Error> {
        self.send_group_with_id(room, text, &omtalk_xmpp::receipts::new_id())
            .await
    }

    /// [`Omemo::send_group`] under the message id `id`; the room sends it back with it.
    pub async fn send_group_with_id(
        &self,
        room: &BareJid,
        text: &str,
        id: &str,
    ) -> Result<SendReport, Error> {
        self.send_group_with(room, text, id, Vec::new()).await
    }

    /// [`Omemo::send_group_with_id`] with more elements beside the encrypted one.
    pub async fn send_group_with(
        &self,
        room: &BareJid,
        text: &str,
        id: &str,
        extra: Vec<Element>,
    ) -> Result<SendReport, Error> {
        let mut report = SendReport::default();
        self.send_reporting(room, true, text, id, extra, |r| report = r)
            .await?;
        Ok(report)
    }

    /// As [`Self::send_with`] or [`Self::send_group_with`], also reporting
    /// devices omitted from a queued message. The return value still distinguishes
    /// a confirmed send from `Error::Xmpp(omtalk_xmpp::Error::Queued)`.
    pub async fn send_reporting(
        &self,
        to: &BareJid,
        room: bool,
        text: &str,
        id: &str,
        extra: Vec<Element>,
        report_to: impl FnOnce(SendReport),
    ) -> Result<(), Error> {
        let (kind, members) = if room {
            let mut members = BTreeSet::new();
            for affiliation in [Affiliation::Owner, Affiliation::Admin, Affiliation::Member] {
                members.extend(self.account.affiliated(to, affiliation).await?);
            }
            if let Some(present) = self.occupants.lock().await.get(to) {
                members.extend(present.values().cloned());
            }
            members.remove(self.account.jid());
            (MessageType::Groupchat, members.into_iter().collect())
        } else {
            (MessageType::Chat, vec![to.clone()])
        };
        let mut state = self.state.lock().await;
        let mut report = SendReport::default();
        let targets = self.targets(&mut state, &members, &mut report).await?;
        if room {
            if !targets.iter().any(|(jid, _)| jid != self.account.jid()) {
                return Err(Error::NoDevices(to.clone()));
            }
        } else if !targets.iter().any(|(jid, _)| jid == to) {
            if report.untrusted.iter().any(|(jid, _)| jid == to) {
                return Err(Error::NoTrustedDevices(to.clone()));
            }
            return Err(Error::NoDevices(to.clone()));
        }
        let encrypted = self.encrypt_for(&mut state, &targets, text)?;
        // Encrypted and kept: the state is free for incoming messages while this one
        // waits for the server's word.
        drop(state);
        let message = with(stanza(kind, to.clone(), encrypted, Some(id)), extra);
        report.devices = targets;
        report.submitted(self.account.send(message).await, report_to)
    }

    /// All devices of `peers` and the own other devices, with a session for each one
    /// reachable; the unreachable ones go into the report.
    async fn targets(
        &self,
        state: &mut State,
        peers: &[BareJid],
        report: &mut SendReport,
    ) -> Result<Vec<(BareJid, DeviceId)>, Error> {
        let own = self.account.jid().clone();
        let mut targets = Vec::new();
        for jid in peers.iter().chain([&own]) {
            if jid != &own && !state.device_lists.contains_key(jid) {
                match self.account.items(jid, DEVICE_LIST_NODE).await {
                    Ok(items) => drop(state.device_lists.insert(jid.clone(), parse_device_list(&items))),
                    // No node: this account does not use OMEMO.
                    Err(omtalk_xmpp::Error::Stanza(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let devices = state.device_lists.get(jid).cloned().unwrap_or_default();
            if devices.is_empty() && jid != &own {
                report.without_omemo.push(jid.clone());
            }
            for device in devices {
                if !(jid == &own && device == state.keys.device_id) {
                    targets.push((jid.clone(), device));
                }
            }
        }

        // Bundles of devices without a session, all requested at once: one by one, a
        // contact with many devices (or dead ones) costs a round trip each.
        let missing: Vec<_> = targets
            .iter()
            .filter(|key| !state.sessions.contains_key(key))
            .cloned()
            .collect();
        let bundles = futures::future::join_all(
            missing
                .iter()
                .map(|(jid, device)| self.fetch_bundle(jid, *device)),
        )
        .await;
        for ((jid, device), bundle) in missing.into_iter().zip(bundles) {
            let started = bundle.and_then(|bundle| {
                let session = Session::initiate(&state.keys, &bundle)?;
                self.record_identity(state, &jid, device, &bundle.identity_key)?;
                Ok(session)
            });
            match started {
                // Saved once it has encrypted something, in `encrypt_for`.
                Ok(session) => drop(state.sessions.insert((jid, device), session)),
                Err(error) => {
                    targets.retain(|key| key != &(jid.clone(), device));
                    report.failed.push((jid, device, error));
                }
            }
        }
        // Devices refused, or new ones not decided on, get nothing; the report says so.
        targets.retain(|(jid, device)| {
            let receives = state.trust_of(jid, *device).receives();
            if !receives {
                report.untrusted.push((jid.clone(), *device));
            }
            receives
        });
        Ok(targets)
    }

    /// The devices `jid` publishes now, each with its identity key and what this device
    /// knows about it: the material for comparing fingerprints with another client.
    /// The devices of `jid` as known here, without asking the server: shown at once,
    /// before [`Omemo::devices`] brings the list as it is now.
    pub async fn known_devices(&self, jid: &BareJid) -> Vec<DeviceInfo> {
        let state = self.state.lock().await;
        let list: BTreeSet<DeviceId> = match state.device_lists.get(jid) {
            Some(list) => list.clone(),
            None => state
                .identities
                .keys()
                .filter(|(owner, _)| owner == jid)
                .map(|(_, d)| *d)
                .collect(),
        };
        list.into_iter()
            .map(|device| {
                let key = (jid.clone(), device);
                DeviceInfo {
                    device,
                    identity_key: state.identities.get(&key).copied(),
                    known_identity_key: state.identities.get(&key).copied(),
                    has_session: state.sessions.contains_key(&key),
                    trust: state.trust_of(jid, device),
                    this_device: jid == self.account.jid() && device == self.device_id,
                }
            })
            .collect()
    }

    pub async fn devices(&self, jid: &BareJid) -> Result<Vec<DeviceInfo>, Error> {
        let list = match self.account.items(jid, DEVICE_LIST_NODE).await {
            Ok(items) => parse_device_list(&items),
            Err(omtalk_xmpp::Error::Stanza(_)) => BTreeSet::new(),
            Err(error) => return Err(error.into()),
        };
        let bundles =
            futures::future::join_all(list.iter().map(|device| self.fetch_bundle(jid, *device))).await;
        let state = self.state.lock().await;
        Ok(list
            .into_iter()
            .zip(bundles)
            .map(|(device, bundle)| {
                let key = (jid.clone(), device);
                DeviceInfo {
                    device,
                    identity_key: bundle.ok().map(|b| b.identity_key),
                    known_identity_key: state.identities.get(&key).copied(),
                    has_session: state.sessions.contains_key(&key),
                    trust: state.trust_of(jid, device),
                    this_device: jid == self.account.jid() && device == self.device_id,
                }
            })
            .collect())
    }

    async fn fetch_bundle(&self, jid: &BareJid, device: DeviceId) -> Result<omemo::Bundle, Error> {
        let items = self.account.items(jid, &bundle_node(device)).await?;
        let item = items.first().ok_or(Error::NoDevices(jid.clone()))?;
        let bundle = xml::Bundle::try_from(item.payload.clone())
            .map_err(|_| omemo_xml::Error::Malformed("bundle does not parse"))?;
        Ok(bundle::from_xml(&bundle)?)
    }

    /// Records a device's first identity key, with the trust it starts with (BTBV), and
    /// refuses a changed one.
    fn record_identity(
        &self,
        state: &mut State,
        jid: &BareJid,
        device: DeviceId,
        key: &[u8; 32],
    ) -> Result<(), Error> {
        match state.check_identity(jid, device, key) {
            Identity::Known => Ok(()),
            Identity::New => {
                self.persist.identity(jid, device, key)?;
                let trust = state.first_trust(jid);
                if trust != Trust::Blind {
                    state.trust.insert((jid.clone(), device), trust);
                    self.persist.trust(jid, device, trust)?;
                }
                Ok(())
            }
            Identity::Changed => Err(Error::IdentityChanged {
                jid: jid.clone(),
                device,
            }),
        }
    }

    fn encrypt_for(
        &self,
        state: &mut State,
        targets: &[(BareJid, DeviceId)],
        text: &str,
    ) -> Result<xml::Encrypted, Error> {
        let sender_device = state.keys.device_id;
        let recipients = state
            .sessions
            .iter_mut()
            .filter(|(key, _)| targets.contains(key))
            .map(|((_, device), session)| (*device, session));
        let encrypted = message::encrypt(sender_device, text.as_bytes(), recipients)?;
        // Every one of these sessions moved a step.
        for (jid, device) in targets {
            self.persist
                .session(jid, *device, &state.sessions[&(jid.clone(), *device)])?;
        }
        Ok(encrypted)
    }

    async fn publish_bundle(&self, state: &State) -> Result<(), Error> {
        let payload: Element = bundle::to_xml(&state.keys.bundle()).into();
        self.account
            .publish(
                &bundle_node(state.keys.device_id),
                Some("current"),
                payload,
                Access::Open,
            )
            .await?;
        Ok(())
    }

    /// Decides about a device: verified, refused, or back to blind trust.
    pub async fn set_trust(&self, jid: &BareJid, device: DeviceId, trust: Trust) -> Result<(), Error> {
        let mut state = self.state.lock().await;
        state.trust.insert((jid.clone(), device), trust);
        self.persist.trust(jid, device, trust)?;
        Ok(())
    }

    /// Takes an old device of one's own off the account's device list, so that nobody
    /// encrypts for it any more. Not this one. A device still in use puts itself back.
    pub async fn remove_own_device(&self, device: DeviceId) -> Result<(), Error> {
        if device == self.device_id {
            return Err(Error::ThisDevice);
        }
        let own = self.account.jid().clone();
        let mut list = own_device_list(&self.account.items(&own, DEVICE_LIST_NODE).await?)?;
        if list.remove(&device) {
            let payload: Element = device_list::to_xml(list.iter().copied()).into();
            self.account
                .publish(DEVICE_LIST_NODE, Some("current"), payload, Access::Open)
                .await?;
        }
        let mut state = self.state.lock().await;
        state.device_lists.insert(own.clone(), list);
        state.sessions.remove(&(own.clone(), device));
        if state.previous_sessions.remove(&(own.clone(), device)).is_some() {
            self.persist.previous_sessions(&own, device, &[])?;
        }
        Ok(())
    }

    /// Makes sure the own device list contains this device, publishing it if not.
    async fn ensure_listed(&self, state: &mut State, mut list: BTreeSet<DeviceId>) -> Result<(), Error> {
        let own = self.account.jid().clone();
        if list.insert(state.keys.device_id) {
            let payload: Element = device_list::to_xml(list.iter().copied()).into();
            self.account
                .publish(DEVICE_LIST_NODE, Some("current"), payload, Access::Open)
                .await?;
        }
        state.device_lists.insert(own, list);
        Ok(())
    }
}

/// Messages reach every device of an account, but some are addressed to only one of
/// them: the answer that completes another device's key exchange, for instance. Not
/// being a recipient is normal.
///
/// Copies of one message are normal too: a message to the own account arrives directly
/// and as a carbon, and the archive repeats live messages. The ratchet refuses the
/// second copy; nothing is lost.
fn ignorable(result: Result<Incoming, Error>) -> Result<Option<Incoming>, Error> {
    match result {
        Err(Error::Omemo(omemo_xml::Error::NotForThisDevice))
        | Err(Error::Omemo(omemo_xml::Error::Omemo(omemo::Error::DuplicateMessage))) => Ok(None),
        other => other.map(Some),
    }
}

/// The own device list, read strictly: no item is an empty list, an item that is not a
/// list is an error. What is published back must keep every device that was there.
fn own_device_list(items: &[PepItem]) -> Result<BTreeSet<DeviceId>, Error> {
    match items.first() {
        None => Ok(BTreeSet::new()),
        Some(item) => xml::DeviceList::try_from(item.payload.clone())
            .map(|list| device_list::from_xml(&list))
            .map_err(|_| Error::UnreadableOwnList),
    }
}

/// Someone else's device list; one that cannot be read is no devices to encrypt for.
fn parse_device_list(items: &[PepItem]) -> BTreeSet<DeviceId> {
    items
        .first()
        .and_then(|item| xml::DeviceList::try_from(item.payload.clone()).ok())
        .map(|list| device_list::from_xml(&list))
        .unwrap_or_default()
}

fn with(mut message: Message, extra: Vec<Element>) -> Message {
    message.payloads.extend(extra);
    message
}

/// An OMEMO message. One with content (text, under the id given) says so twice for clients that cannot
/// read it: the encryption mark (XEP-0380) and a fallback body. A key exchange answer or
/// heartbeat carries neither: it reaches every device of the account but concerns one,
/// and the mark alone makes the others show "could not be decrypted" for nothing.
fn stanza(type_: MessageType, to: BareJid, encrypted: xml::Encrypted, content: Option<&str>) -> Message {
    let mut message = Message::new_with_type(type_, Some(to.into())).with_payload(encrypted);
    // Archive it (MAM) and keep it for offline delivery even without a body.
    message
        .payloads
        .push(Element::builder("store", "urn:xmpp:hints").build());
    if let Some(id) = content {
        omtalk_xmpp::receipts::mark_outgoing(&mut message, id);
        message = message
            .with_payload(ExplicitMessageEncryption {
                namespace: omemo::NAMESPACE.into(),
                name: Some("OMEMO".into()),
            })
            .with_body(Lang::default(), FALLBACK_BODY.into());
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_stanza_still_reports_omitted_devices_once() {
        use omtalk_xmpp::Error as Xmpp;
        let peer: BareJid = "peer@example.org".parse().unwrap();
        for result in [Ok(()), Err(Xmpp::Queued), Err(Xmpp::Stopped)] {
            let queued = matches!(result, Err(Xmpp::Queued));
            let confirmed = result.is_ok();
            let report = SendReport {
                devices: vec![(peer.clone(), 1)],
                failed: vec![(peer.clone(), 2, Xmpp::Timeout.into())],
                untrusted: vec![(peer.clone(), 3)],
                without_omemo: vec!["other@example.org".parse().unwrap()],
            };
            let mut observed = None;
            let status = report.submitted(result, |r| observed = Some(r));
            assert_eq!(matches!(status, Err(Error::Xmpp(Xmpp::Queued))), queued);
            assert_eq!(status.is_ok(), confirmed);
            match status {
                Ok(()) | Err(Error::Xmpp(Xmpp::Queued)) => {
                    let r = observed.unwrap();
                    assert_eq!(r.devices[0].1, 1);
                    assert_eq!(r.failed[0].1, 2);
                    assert_eq!(r.untrusted[0].1, 3);
                    assert_eq!(r.without_omemo.len(), 1);
                }
                Err(Error::Xmpp(Xmpp::Stopped)) => assert!(observed.is_none()),
                Err(other) => panic!("unexpected send status: {other}"),
            }
        }
    }

    #[tokio::test]
    async fn archived_room_readers_keep_the_marker_time_and_never_become_chat_text() {
        let mut config = omtalk_xmpp::AccountConfig::new("me@localhost".parse().unwrap(), "unused");
        config.server = omtalk_xmpp::Server::StartTls {
            host: "127.0.0.1".into(),
            port: 9,
        };
        let (mut accounts, _events) = omtalk_xmpp::Accounts::new();
        let account = accounts.add(config).await;
        let omemo = Omemo::new(account, State::new(omemo::OwnKeys::generate(0).unwrap()));
        let room: BareJid = "room@muc.localhost".parse().unwrap();
        let xml = "<message xmlns='jabber:client' type='groupchat' from='room@muc.localhost/Anya'><displayed xmlns='urn:xmpp:chat-markers:0' id='referenced-message'/><x xmlns='http://jabber.org/protocol/muc#user'><item jid='anya@localhost'/></x><delay xmlns='urn:xmpp:delay' stamp='2026-11-05T10:00:00Z'/></message>";
        let archived = omtalk_xmpp::mam::Archived {
            id: "marker-archive-id".into(),
            stamp: Some("2026-11-06T10:00:00Z".parse().unwrap()),
            message: xml
                .parse::<xmpp_parsers::minidom::Element>()
                .unwrap()
                .try_into()
                .unwrap(),
        };
        let mut caught = CatchUp::default();
        omemo
            .open_archived(Some(&room), archived.clone(), &mut caught)
            .await;
        assert!(caught.messages.is_empty() && caught.failed.is_empty() && caught.marks.is_empty());
        assert_eq!(caught.room_reads.len(), 1);
        let mark = &caught.room_reads[0];
        assert_eq!(mark.message, "referenced-message");
        assert_eq!(mark.real_jid.as_ref().unwrap().as_str(), "anya@localhost");
        assert_eq!(mark.at, Some(archived.stamp.as_ref().unwrap().0.timestamp()));
        let mut elsewhere = CatchUp::default();
        omemo
            .open_archived(
                Some(&"other@muc.localhost".parse().unwrap()),
                archived.clone(),
                &mut elsewhere,
            )
            .await;
        omemo.open_archived(None, archived, &mut elsewhere).await;
        assert!(elsewhere.room_reads.is_empty() && elsewhere.marks.is_empty());
    }

    #[test]
    fn the_own_device_list_is_read_strictly_or_not_at_all() {
        let item = |payload: &str| PepItem {
            id: Some("current".into()),
            payload: payload.parse().unwrap(),
        };
        assert_eq!(
            own_device_list(&[]).unwrap(),
            BTreeSet::new(),
            "no item: no devices yet"
        );
        let list =
            item(r#"<list xmlns="eu.siacs.conversations.axolotl"><device id="1"/><device id="2"/></list>"#);
        assert_eq!(own_device_list(&[list]).unwrap(), BTreeSet::from([1, 2]));
        let other = item(r#"<something xmlns="urn:example"/>"#);
        assert!(
            matches!(
                own_device_list(std::slice::from_ref(&other)),
                Err(Error::UnreadableOwnList)
            ),
            "not a list: nothing to publish over"
        );
        assert!(
            parse_device_list(&[other]).is_empty(),
            "someone else's: just no devices"
        );
    }

    #[tokio::test]
    async fn a_new_session_discards_old_nick_mappings_but_resumption_keeps_them() {
        let mut config = omtalk_xmpp::AccountConfig::new("me@localhost".parse().unwrap(), "unused");
        config.server = omtalk_xmpp::Server::StartTls {
            host: "127.0.0.1".into(),
            port: 9,
        };
        let (mut accounts, _events) = omtalk_xmpp::Accounts::new();
        let account = accounts.add(config).await;
        let omemo = Omemo::new(account, State::new(omemo::OwnKeys::generate(0).unwrap()));
        let real: BareJid = "departed@example.org".parse().unwrap();
        let rooms: Vec<BareJid> = ["one@muc.localhost", "two@muc.localhost"]
            .into_iter()
            .map(|r| r.parse().unwrap())
            .collect();
        for room in &rooms {
            omemo
                .occupants
                .lock()
                .await
                .insert(room.clone(), [("old-nick".into(), real.clone())].into());
        }
        let online = |resumed| Event::Online {
            jid: "me@localhost/device".parse().unwrap(),
            resumed,
        };
        omemo.handle(&online(true)).await.unwrap();
        for room in &rooms {
            assert_eq!(omemo.occupants(room).await.get("old-nick"), Some(&real));
        }
        omemo.handle(&online(false)).await.unwrap();
        for room in &rooms {
            assert!(
                omemo.occupants(room).await.is_empty(),
                "a departed nickname must not resolve to the previous session's JID"
            );
        }
    }

    #[tokio::test]
    async fn failed_history_write_does_not_consume_a_received_encrypted_message() {
        let me: BareJid = "me@localhost".parse().unwrap();
        let other: BareJid = "friend@localhost".parse().unwrap();
        let mut config = omtalk_xmpp::AccountConfig::new(me.clone(), "unused");
        config.server = omtalk_xmpp::Server::StartTls {
            host: "127.0.0.1".into(),
            port: 9,
        };
        let (mut accounts, _events) = omtalk_xmpp::Accounts::new();
        let local = omemo::OwnKeys::generate(0).unwrap();
        let remote = omemo::OwnKeys::generate(0).unwrap();
        let mut session = omemo::Session::initiate(&remote, &local.bundle()).unwrap();
        let encrypted = message::encrypt(
            remote.device_id,
            b"saved later",
            [(local.device_id, &mut session)],
        )
        .unwrap();
        let omemo = Omemo::new(accounts.add(config).await, State::new(local));
        let mut tries = 0;
        for _ in 0..2 {
            let envelope = envelope::Envelope {
                peer: other.clone(),
                sender: other.clone(),
                nick: None,
                direction: Direction::Incoming,
                content: Content::Omemo(encrypted.clone()),
                meta: Default::default(),
            };
            let result = omemo
                .open_envelope(envelope, Some(99), Some("server-id".into()), |message| {
                    assert_eq!(message.text.as_deref(), Some("saved later"));
                    assert_eq!(message.archive_id.as_deref(), Some("server-id"));
                    assert_eq!(message.at, Some(99));
                    tries += 1;
                    Err(crate::PersistError("history unavailable".into()))
                })
                .await;
            assert!(matches!(result, Err(Error::Persist(_))));
        }
        assert_eq!(tries, 2, "the retry must still deliver the decrypted text");
    }

    #[tokio::test]
    async fn audit_fresh_session_cursor() {
        let me: BareJid = "me@localhost".parse().unwrap();
        let mut config = omtalk_xmpp::AccountConfig::new(me.clone(), "unused");
        config.server = omtalk_xmpp::Server::StartTls {
            host: "127.0.0.1".into(),
            port: 9,
        };
        let (mut accounts, _events) = omtalk_xmpp::Accounts::new();
        let omemo = Omemo::new(
            accounts.add(config).await,
            State::new(omemo::OwnKeys::generate(0).unwrap()),
        );
        omemo.set_archive_position(&me, "A").await.unwrap();
        omemo.caught_up.lock().await.ready.insert(me.clone());
        let epoch = omemo.caught_up.lock().await.epoch;
        omemo
            .handle(&Event::Online {
                jid: "me@localhost/desktop".parse().unwrap(),
                resumed: true,
            })
            .await
            .unwrap();
        assert!(omemo.archive_session(epoch).await.unwrap().ready.contains(&me));
        omemo
            .handle(&Event::Online {
                jid: "me@localhost/desktop".parse().unwrap(),
                resumed: false,
            })
            .await
            .unwrap();
        assert!(omemo.archive_session(epoch).await.is_err());
        let stanza:omtalk_xmpp::Element=r#"<message xmlns='jabber:client' from='friend@localhost/phone' to='me@localhost/desktop' type='chat'><body>new</body><stanza-id xmlns='urn:xmpp:sid:0' by='me@localhost' id='C'/></message>"#.parse().unwrap();
        let m = omemo
            .handle(&Event::Message(Box::new(stanza.try_into().unwrap())))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m.archive_id.as_deref(), Some("C"));
        let position = omemo.state.lock().await.archive_positions.get(&me).cloned();
        assert_eq!(position.as_deref(), Some("A"));
        omemo.caught_up.lock().await.ready.insert(me.clone());
        let stanza: omtalk_xmpp::Element = r#"<message xmlns='jabber:client' from='friend@localhost/phone' to='me@localhost/desktop' type='chat'><body>unsaved</body><stanza-id xmlns='urn:xmpp:sid:0' by='me@localhost' id='D'/></message>"#.parse().unwrap();
        let result = omemo
            .handle_with(&Event::Message(Box::new(stanza.try_into().unwrap())), |_| {
                Err(crate::PersistError("write failed".into()))
            })
            .await;
        assert!(result.is_err());
        omemo.live_archive_position(&me, "E").await.unwrap();
        assert_eq!(
            omemo
                .state
                .lock()
                .await
                .archive_positions
                .get(&me)
                .map(String::as_str),
            Some("A")
        );
    }
    fn encrypted(payload: bool) -> xml::Encrypted {
        xml::Encrypted {
            header: xml::Header {
                sid: 1,
                keys: Vec::new(),
                iv: xml::IV { data: vec![0; 12] },
            },
            payload: payload.then(|| xml::Payload { data: vec![1, 2, 3] }),
        }
    }

    #[test]
    fn only_messages_with_text_carry_the_encryption_mark_and_fallback() {
        let to: BareJid = "bob@example.org".parse().unwrap();
        let eme = |m: &Message| m.payloads.iter().any(|p| p.is("encryption", "urn:xmpp:eme:0"));
        let text = stanza(MessageType::Chat, to.clone(), encrypted(true), Some("m1"));
        assert!(eme(&text) && !text.bodies.is_empty());
        let empty = stanza(MessageType::Chat, to, encrypted(false), None);
        assert!(!eme(&empty) && empty.bodies.is_empty(), "{empty:?}");
        assert!(
            empty.payloads.iter().any(|p| p.is("store", "urn:xmpp:hints")),
            "still kept for offline"
        );
    }
}
