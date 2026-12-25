//! Chat history and the rooms to enter on start, per account.

use omtalk_xmpp::BareJid;
use rusqlite::{OptionalExtension, params};

use crate::{Error, Store, parse_jid};

/// Schema 3; listed in `MIGRATIONS`.
pub(crate) const MIGRATION: &str = "
    CREATE TABLE messages (
        account   TEXT NOT NULL,
        chat      TEXT NOT NULL,
        sender    TEXT NOT NULL,
        nick      TEXT,
        outgoing  INTEGER NOT NULL,
        encrypted INTEGER NOT NULL,
        body      TEXT NOT NULL,
        at        INTEGER NOT NULL
    );
    CREATE INDEX messages_by_chat ON messages (account, chat, at);
    CREATE TABLE rooms (
        account TEXT NOT NULL,
        room    TEXT NOT NULL,
        nick    TEXT NOT NULL,
        PRIMARY KEY (account, room)
    );
";

/// Schema 9: a message's id (receipts, markers and replies name it) and, for one's own,
/// how far it got: [`Delivery`] codes, the reason with a failure.
pub(crate) const MIGRATION_DELIVERY: &str = "
    ALTER TABLE messages ADD COLUMN id TEXT;
    ALTER TABLE messages ADD COLUMN delivery INTEGER;
    ALTER TABLE messages ADD COLUMN failure TEXT;
    CREATE INDEX messages_by_id ON messages (account, id);
";

/// Schema 10: the body is a file its sender shared (XEP-0066), not a link written.
pub(crate) const MIGRATION_SHARED: &str = "
    ALTER TABLE messages ADD COLUMN shared INTEGER NOT NULL DEFAULT 0;
";

/// Schema 11: what the message answers, the archive's id for it (a reply in a room
/// names that), and whether it came from a device not trusted: kept, so that after a
/// restart a reply still shows what it answers and a ⚠ stays.
pub(crate) const MIGRATION_REPLIES: &str = "
    ALTER TABLE messages ADD COLUMN reply_to TEXT;
    ALTER TABLE messages ADD COLUMN archive_id TEXT;
    ALTER TABLE messages ADD COLUMN untrusted INTEGER NOT NULL DEFAULT 0;
";

/// Schema 12: chats known without a message kept, as one a new device finds in the
/// account's archive with nothing it can read: still listed after a restart.
pub(crate) const MIGRATION_KNOWN: &str = "
    CREATE TABLE known_chats (
        account TEXT NOT NULL,
        chat    TEXT NOT NULL,
        PRIMARY KEY (account, chat)
    );
";

/// Schema 14: the message was corrected (XEP-0308): its body is the corrected text.
pub(crate) const MIGRATION_EDITED: &str = "
    ALTER TABLE messages ADD COLUMN edited INTEGER NOT NULL DEFAULT 0;
";

/// How far one's own message got, as kept: each step only moves forward, and a failure
/// is final.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    Delivered,
    Read,
    Failed(String),
}

impl Delivery {
    fn code(&self) -> i64 {
        match self {
            Delivery::Sent => 1,
            Delivery::Delivered => 2,
            Delivery::Read => 3,
            Delivery::Failed(_) => 9,
        }
    }

    fn from_code(code: Option<i64>, failure: Option<String>) -> Option<Self> {
        match code? {
            1 => Some(Delivery::Sent),
            2 => Some(Delivery::Delivered),
            3 => Some(Delivery::Read),
            9 => Some(Delivery::Failed(failure.unwrap_or_default())),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    /// SQLite identity for stable paging within equal timestamps. None before insertion.
    pub rowid: Option<i64>,
    /// A receipt for an edit names the edit, not the original.
    pub correction_id: Option<String>,
    /// The peer, or the room.
    pub chat: BareJid,
    pub sender: BareJid,
    pub nick: Option<String>,
    pub outgoing: bool,
    pub encrypted: bool,
    pub body: String,
    /// Unix time, seconds.
    pub at: i64,
    /// The sender's id for it, if it named one.
    pub id: Option<String>,
    /// For one's own, sent from here: how far it got.
    pub delivery: Option<Delivery>,
    /// The body is a file shared, not a link written (XEP-0066).
    pub shared_file: bool,
    /// The id of the message this one answers (XEP-0461).
    pub reply_to: Option<String>,
    /// The archive's id for it (the room's, in a room).
    pub archive_id: Option<String>,
    /// Written on a device refused or not decided on.
    pub untrusted: bool,
    /// Corrected since (XEP-0308).
    pub edited: bool,
}

/// A chat with history, newest activity first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatSummary {
    pub chat: BareJid,
    pub last_at: i64,
}

/// Archive stanza IDs identify a message within one account/chat even when a
/// bridge changes its sender JID or omits the message ID in its MAM copy. Keep
/// original rows intact: local read frontiers use their stable rowids.
pub(crate) const MIGRATION_ARCHIVE_ID: &str = "
CREATE INDEX messages_by_archive ON messages(account, chat, archive_id);
CREATE VIEW message_history AS
SELECT m.rowid AS rowid, m.account, m.chat, m.sender, m.nick, m.outgoing,
       m.encrypted, m.body, m.at,
       COALESCE(NULLIF(m.id, ''), (
           SELECT NULLIF(d.id, '') FROM messages d
           WHERE d.account=m.account AND d.chat=m.chat AND d.archive_id=m.archive_id
             AND NULLIF(d.id, '') IS NOT NULL
           ORDER BY d.rowid LIMIT 1
       )) AS id,
       m.delivery, m.failure, m.shared, m.reply_to, m.archive_id, m.untrusted, m.edited
FROM messages m
WHERE NULLIF(m.archive_id, '') IS NULL OR NOT EXISTS (
    SELECT 1 FROM messages d
    WHERE d.account=m.account AND d.chat=m.chat AND d.archive_id=m.archive_id
      AND d.rowid<m.rowid
);
";

/// Keep the current edit's ID outside the original stanza, which remains
/// the target of replies. Its logical key survives VACUUM and is scoped to
/// the account, chat and author even when they reuse client IDs.
pub(crate) const HISTORY_EXTENSIONS: &str = "
    CREATE INDEX IF NOT EXISTS messages_by_author_id
        ON messages(account, chat, id, sender, outgoing, nick, archive_id);
    CREATE TABLE IF NOT EXISTS message_corrections (
        account TEXT NOT NULL, chat TEXT NOT NULL, original_id TEXT NOT NULL,
        sender TEXT NOT NULL, nick TEXT NOT NULL, outgoing INTEGER NOT NULL,
        at INTEGER NOT NULL, current_id TEXT NOT NULL,
        PRIMARY KEY (account,chat,original_id,sender,nick,outgoing,at)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS corrections_by_id
        ON message_corrections(account,current_id,original_id);
    CREATE VIEW IF NOT EXISTS message_versions AS
        SELECT m.rowid AS rowid, m.*, c.current_id AS correction_id
        FROM messages m LEFT JOIN message_corrections c
          ON c.account=m.account AND c.chat=m.chat AND c.original_id=m.id
          AND c.sender=m.sender AND c.nick=COALESCE(m.nick,'') AND c.outgoing=m.outgoing AND c.at=m.at;
    CREATE TRIGGER IF NOT EXISTS forget_message_version AFTER DELETE ON messages
    BEGIN
        DELETE FROM message_corrections
        WHERE account=OLD.account AND chat=OLD.chat AND original_id=OLD.id
        AND sender=OLD.sender AND nick=COALESCE(OLD.nick,'') AND outgoing=OLD.outgoing AND at=OLD.at;
    END;
";

/// Update all payload and delivery fields of one version together. No
/// previous text is kept in the database for a possible later rejection.
fn write_version(
    db: &rusqlite::Connection,
    row: i64,
    data: &StoredMessage,
    edited: bool,
    current_id: Option<&str>,
) -> Result<(), Error> {
    db.execute(
        "UPDATE messages SET body=?2, edited=?3, encrypted=?4, untrusted=?5, shared=?6, reply_to=?7,
             delivery=?8, failure=?9 WHERE rowid=?1",
        params![
            row,
            data.body,
            edited,
            data.encrypted,
            data.untrusted,
            data.shared_file,
            data.reply_to,
            data.delivery.as_ref().map(Delivery::code),
            match &data.delivery {
                Some(Delivery::Failed(why)) => Some(why.as_str()),
                _ => None,
            }
        ],
    )?;
    if let Some(current) = current_id.filter(|id| !id.is_empty()) {
        db.execute(
            "INSERT OR REPLACE INTO message_corrections (account,chat,original_id,sender,nick,outgoing,at,current_id)
             SELECT account,chat,id,sender,COALESCE(nick,''),outgoing,at,?2 FROM messages WHERE rowid=?1",
            params![row, current],
        )?;
    } else {
        db.execute(
            "DELETE FROM message_corrections WHERE (account,chat,original_id,sender,nick,outgoing,at) =
             (SELECT account,chat,id,sender,COALESCE(nick,''),outgoing,at FROM messages WHERE rowid=?1)",
            [row],
        )?;
    }
    Ok(())
}

impl Store {
    pub fn save_message(&self, account: &BareJid, message: &StoredMessage) -> Result<(), Error> {
        self.save_history(account, message, false).map(drop)
    }

    /// Keep a newly delivered message and the start of an as-yet unread chat
    /// together. A historical page requested by scrolling is not new activity.
    pub fn save_history(
        &self,
        account: &BareJid,
        message: &StoredMessage,
        activity: bool,
    ) -> Result<i64, Error> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let chat = message.chat.as_str();
        let archive = message.archive_id.as_deref().filter(|s| !s.is_empty());
        let client = message.id.as_deref().filter(|s| !s.is_empty());
        // Two separate indexed probes. An archive ID supersedes differences in
        // the sender JID between a live bridge and its archived representation.
        let mut existing = None;
        if let Some(archive) = archive {
            existing = tx.query_row(
                "SELECT rowid FROM messages WHERE account=?1 AND chat=?2 AND archive_id=?3 ORDER BY rowid LIMIT 1",
                params![account.as_str(), chat, archive], |r| r.get::<_, i64>(0),
            ).optional()?;
        }
        if existing.is_none()
            && let Some(id) = client
        {
            existing = tx
                .query_row(
                    "SELECT rowid FROM messages WHERE account=?1 AND chat=?2 AND id=?3
                   AND sender=?4 AND outgoing=?5 AND (sender<>chat OR outgoing=1 OR nick IS ?6)
                   AND (?7 IS NULL OR NULLIF(archive_id,'') IS NULL)
                 ORDER BY rowid LIMIT 1",
                    params![
                        account.as_str(),
                        chat,
                        id,
                        message.sender.as_str(),
                        message.outgoing,
                        message.nick,
                        archive
                    ],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?;
        }
        let rowid = if let Some(rowid) = existing {
            // An archived copy can fill gaps, but must not undo an edit, change
            // the display order, or cause a closed conversation to reopen.
            tx.execute(
                "UPDATE messages SET id=COALESCE(NULLIF(id,''),?2), archive_id=COALESCE(NULLIF(archive_id,''),?3),
                    shared=CASE WHEN edited=1 THEN shared ELSE MAX(shared,?4) END,
                    reply_to=CASE WHEN edited=1 THEN reply_to ELSE COALESCE(reply_to,?5) END
                 WHERE rowid=?1",
                params![rowid, client, archive, message.shared_file, message.reply_to],
            )?;
            rowid
        } else {
            tx.execute(
                "INSERT INTO messages (account,chat,sender,nick,outgoing,encrypted,body,at,id,delivery,failure,shared,reply_to,archive_id,untrusted,edited)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                params![account.as_str(), chat, message.sender.as_str(), message.nick, message.outgoing,
                    message.encrypted, message.body, message.at, client, message.delivery.as_ref().map(Delivery::code),
                    match &message.delivery { Some(Delivery::Failed(why)) => Some(why.as_str()), _ => None },
                    message.shared_file, message.reply_to, archive, message.untrusted, message.edited],
            )?;
            let rowid = tx.last_insert_rowid();
            tx.execute(
                "DELETE FROM closed_chats WHERE account=?1 AND chat=?2",
                params![account.as_str(), chat],
            )?;
            if activity && !message.outgoing {
                crate::read::first_unread(&tx, account, &message.chat, rowid)?;
            }
            rowid
        };
        tx.commit()?;
        Ok(rowid)
    }

    /// Only our own encrypted echo lacks a body. Incoming room IDs must be
    /// matched by author through save_history, never by client ID alone.
    pub fn set_archive_id(
        &self,
        account: &BareJid,
        chat: &BareJid,
        id: &str,
        outgoing: bool,
        archive_id: &str,
    ) -> Result<(), Error> {
        if outgoing && !id.is_empty() && !archive_id.is_empty() {
            self.db.lock().unwrap().execute(
                "UPDATE messages SET archive_id=?4 WHERE rowid=(
                   SELECT rowid FROM messages WHERE account=?1 AND chat=?2 AND id=?3 AND outgoing=1
                     AND sender=?1 AND NULLIF(archive_id,'') IS NULL ORDER BY rowid DESC LIMIT 1
                 ) AND NOT EXISTS (SELECT 1 FROM messages WHERE account=?1 AND chat=?2 AND archive_id=?4)",
                params![account.as_str(), chat.as_str(), id, archive_id],
            )?;
        }
        Ok(())
    }

    /// A correction changes the payload, including its protection and media
    /// metadata. Keep the original position and IDs used by existing replies.
    pub fn correct_message_metadata(
        &self,
        account: &BareJid,
        id: &str,
        incoming: &StoredMessage,
    ) -> Result<bool, Error> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((row, old)) = tx
            .query_row(
                "SELECT rowid,correction_id FROM message_versions
                WHERE account=?1 AND chat=?2 AND id=?3 AND outgoing=?4 AND (outgoing=1 OR nick IS ?5)
                  AND (outgoing=1 OR sender=?6 OR sender=chat OR ?6=chat)
                ORDER BY at DESC,rowid DESC LIMIT 1",
                params![
                    account.as_str(),
                    incoming.chat.as_str(),
                    id,
                    incoming.outgoing,
                    incoming.nick,
                    incoming.sender.as_str()
                ],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?
        else {
            return Ok(false);
        };
        if old.is_some() && old == incoming.id {
            return Ok(true); // A later echo cannot regress a delivery acknowledgement.
        }
        write_version(&tx, row, incoming, true, incoming.id.as_deref())?;
        tx.commit()?;
        Ok(true)
    }

    /// Restore only the rejected version. A rejection delivered after another
    /// edit succeeded must leave the later edit untouched.
    pub fn rollback_correction(
        &self,
        account: &BareJid,
        original_id: &str,
        rejected_id: &str,
        previous: &StoredMessage,
    ) -> Result<bool, Error> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(row) = tx
            .query_row(
                "SELECT rowid FROM message_versions
             WHERE account=?1 AND chat=?2 AND outgoing=1 AND id=?3 AND correction_id=?4
             ORDER BY at DESC,rowid DESC LIMIT 1",
                params![account.as_str(), previous.chat.as_str(), original_id, rejected_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        write_version(
            &tx,
            row,
            previous,
            previous.edited,
            previous.correction_id.as_deref(),
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Corrects a direct message or one's own message in any chat.
    pub fn correct_message(
        &self,
        account: &BareJid,
        chat: &BareJid,
        id: &str,
        outgoing: bool,
        body: &str,
    ) -> Result<bool, Error> {
        self.correct_message_from(account, chat, id, outgoing, None, body)
    }

    /// Incoming room message IDs belong to their author. A matching client ID
    /// from another occupant leaves the original intact.
    pub fn correct_message_from(
        &self,
        account: &BareJid,
        chat: &BareJid,
        id: &str,
        outgoing: bool,
        nick: Option<&str>,
        body: &str,
    ) -> Result<bool, Error> {
        let changed = self.db.lock().unwrap().execute(
            "UPDATE messages SET body = ?5, edited = 1
             WHERE account = ?1 AND chat = ?2 AND id = ?3 AND outgoing = ?4
               AND (outgoing = 1 OR nick IS ?6)",
            params![account.as_str(), chat.as_str(), id, outgoing, body, nick],
        )?;
        Ok(changed > 0)
    }

    pub fn set_delivery_in(
        &self,
        account: &BareJid,
        chat: &BareJid,
        id: &str,
        delivery: &Delivery,
    ) -> Result<(), Error> {
        self.update_delivery(account, Some(chat), id, delivery, false)
    }

    pub fn set_read_up_to(&self, account: &BareJid, chat: &BareJid, id: &str) -> Result<(), Error> {
        self.update_delivery(account, Some(chat), id, &Delivery::Read, true)
    }

    pub fn set_delivery(&self, account: &BareJid, id: &str, delivery: &Delivery) -> Result<(), Error> {
        self.update_delivery(account, None, id, delivery, false)
    }

    /// The original id remains the address for replies. Delivery belongs to
    /// the current version only, even after closing the chat or restarting.
    fn update_delivery(
        &self,
        account: &BareJid,
        chat: Option<&BareJid>,
        id: &str,
        delivery: &Delivery,
        through: bool,
    ) -> Result<(), Error> {
        let db = self.db.lock().unwrap();
        let row: Option<(i64,i64)> = db.query_row(
            "SELECT rowid,at FROM message_versions
             WHERE account=?1 AND (?2 IS NULL OR chat=?2) AND outgoing=1
               AND id IN (SELECT ?3 UNION ALL SELECT original_id FROM message_corrections WHERE account=?1 AND current_id=?3)
               AND COALESCE(correction_id,id)=?3 LIMIT 1",
            params![account.as_str(), chat.map(|j| j.as_str()), id],
            |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?;
        let Some((row, at)) = row else { return Ok(()) };
        if through {
            db.execute(
                "UPDATE messages SET delivery=3, failure=NULL WHERE account=?1 AND chat=?2 AND outgoing=1
                   AND delivery IN (1,2) AND (at,rowid)<=(?3,?4)",
                params![account.as_str(), chat.map(|j| j.as_str()), at, row],
            )?;
        } else {
            db.execute(
                "UPDATE messages SET delivery=?2,failure=?3 WHERE rowid=?1 AND (delivery IS NULL OR delivery<?2)",
                params![row, delivery.code(), match delivery { Delivery::Failed(why) => Some(why.as_str()), _ => None }],
            )?;
        }
        Ok(())
    }

    /// Resolve room-assigned IDs in batches, using the same stable ordering as
    /// history. Opaque IDs must never be ordered lexically.
    pub fn room_message_positions(
        &self,
        account: &BareJid,
        room: &BareJid,
        ids: &[String],
    ) -> Result<std::collections::BTreeMap<String, (i64, i64)>, Error> {
        let db = self.db.lock().unwrap();
        let mut positions = std::collections::BTreeMap::new();
        for chunk in ids.chunks(256) {
            let slots = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT archive_id, at, rowid FROM message_history WHERE account = ? AND chat = ? AND archive_id IN ({slots}) ORDER BY at, rowid"
            );
            let mut query = db.prepare(&sql)?;
            let values = [account.as_str(), room.as_str()]
                .into_iter()
                .chain(chunk.iter().map(String::as_str));
            let rows = query.query_map(rusqlite::params_from_iter(values), |r| {
                Ok((r.get::<_, String>(0)?, (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))
            })?;
            for row in rows {
                let (id, position) = row?;
                positions.insert(id, position);
            }
        }
        Ok(positions)
    }

    /// The last `limit` messages of a chat, oldest first.
    pub fn recent_messages(
        &self,
        account: &BareJid,
        chat: &BareJid,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, Error> {
        self.older_messages(account, chat, 0, limit)
    }

    /// [`Store::recent_messages`] past the newest `skip`: the page before what is shown,
    /// oldest first.
    pub fn older_messages(
        &self,
        account: &BareJid,
        chat: &BareJid,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, Error> {
        let mut messages = self.read_messages(
            chat,
            "WHERE account = ?1 AND chat = ?2 ORDER BY at DESC, rowid DESC LIMIT ?3 OFFSET ?4",
            params![account.as_str(), chat.as_str(), limit as i64, skip as i64],
        )?;
        messages.reverse();
        Ok(messages)
    }

    /// The messages of `chat` from the time `at` on, oldest first, at most `limit`: a
    /// chat shown from a message found by [`Store::search`].
    pub fn messages_since(
        &self,
        account: &BareJid,
        chat: &BareJid,
        at: i64,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, Error> {
        self.read_messages(
            chat,
            "WHERE account = ?1 AND chat = ?2 AND at >= ?3 ORDER BY at, rowid LIMIT ?4",
            params![account.as_str(), chat.as_str(), at, limit as i64],
        )
    }

    pub fn messages_before(
        &self,
        account: &BareJid,
        chat: &BareJid,
        (at, row): (i64, i64),
        limit: usize,
    ) -> Result<Vec<StoredMessage>, Error> {
        let mut messages = self.read_messages(
            chat,
            "WHERE account=?1 AND chat=?2 AND (at,rowid)<(?3,?4) ORDER BY at DESC,rowid DESC LIMIT ?5",
            params![account.as_str(), chat.as_str(), at, row, limit as i64],
        )?;
        messages.reverse();
        Ok(messages)
    }

    pub fn messages_from(
        &self,
        account: &BareJid,
        chat: &BareJid,
        (at, row): (i64, i64),
        limit: usize,
    ) -> Result<Vec<StoredMessage>, Error> {
        self.read_messages(
            chat,
            "WHERE account=?1 AND chat=?2 AND (at,rowid)>=(?3,?4) ORDER BY at,rowid LIMIT ?5",
            params![account.as_str(), chat.as_str(), at, row, limit as i64],
        )
    }

    /// The oldest incoming line represented by an unread counter. Outgoing
    /// messages interspersed in the page do not consume the counter.
    pub fn unread_start(
        &self,
        account: &BareJid,
        chat: &BareJid,
        count: usize,
    ) -> Result<Option<(i64, i64)>, Error> {
        Ok(self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT at,rowid FROM message_history WHERE account=?1 AND chat=?2 AND outgoing=0
             ORDER BY at DESC,rowid DESC LIMIT 1 OFFSET ?3",
                params![account.as_str(), chat.as_str(), count.saturating_sub(1) as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// SQLite folds only ASCII case. Fold each body in Rust, stop at the
    /// requested number of hits and release the store between scan batches.
    pub fn search(
        &self,
        account: &BareJid,
        chat: &BareJid,
        words: &str,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, Error> {
        const BATCH: usize = 256;
        let words = words.to_lowercase();
        let mut found = Vec::new();
        let mut before = (i64::MAX, i64::MAX);
        while found.len() < limit {
            let db = self.db.lock().unwrap();
            let mut query = db.prepare_cached(
                "SELECT body, at, rowid FROM message_history WHERE account=?1 AND chat=?2
                 AND (at,rowid)<(?3,?4) ORDER BY at DESC,rowid DESC LIMIT ?5",
            )?;
            let mut rows = query.query(params![
                account.as_str(),
                chat.as_str(),
                before.0,
                before.1,
                BATCH as i64
            ])?;
            let mut fetch = db.prepare_cached(&format!("{} WHERE rowid=?1", Self::PROJECTION))?;
            for _ in 0..BATCH {
                let Some(row) = rows.next()? else { return Ok(found) };
                before = (row.get(1)?, row.get(2)?);
                if row.get::<_, String>(0)?.to_lowercase().contains(&words) {
                    let mut hit = fetch.query([before.1])?;
                    if let Some(record) = hit.next()? {
                        found.push(Self::stored(chat, record)?);
                        if found.len() == limit {
                            break;
                        }
                    }
                }
            }
        }
        Ok(found)
    }

    const PROJECTION: &str =
        "SELECT sender,nick,outgoing,encrypted,body,at,id,delivery,failure,shared,reply_to,
           archive_id,untrusted,edited,rowid,
           CASE WHEN edited=1 THEN (SELECT correction_id FROM message_versions WHERE rowid=message_history.rowid) END
         FROM message_history";

    fn stored(chat: &BareJid, row: &rusqlite::Row<'_>) -> Result<StoredMessage, Error> {
        Ok(StoredMessage {
            rowid: Some(row.get(14)?),
            correction_id: row.get(15)?,
            chat: chat.clone(),
            sender: parse_jid(&row.get::<_, String>(0)?)?,
            nick: row.get(1)?,
            outgoing: row.get(2)?,
            encrypted: row.get(3)?,
            body: row.get(4)?,
            at: row.get(5)?,
            id: row.get(6)?,
            delivery: Delivery::from_code(row.get(7)?, row.get(8)?),
            shared_file: row.get(9)?,
            reply_to: row.get(10)?,
            archive_id: row.get(11)?,
            untrusted: row.get(12)?,
            edited: row.get(13)?,
        })
    }

    fn read_messages(
        &self,
        chat: &BareJid,
        rest: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<StoredMessage>, Error> {
        let db = self.db.lock().unwrap();
        let mut query = db.prepare_cached(&format!("{} {rest}", Self::PROJECTION))?;
        let mut rows = query.query(params)?;
        let mut messages = Vec::new();
        while let Some(row) = rows.next()? {
            messages.push(Self::stored(chat, row)?);
        }
        Ok(messages)
    }

    /// When the message the archive calls `archive_id` came, if it is kept here.
    pub fn archive_time(
        &self,
        account: &BareJid,
        chat: &BareJid,
        archive_id: &str,
    ) -> Result<Option<i64>, Error> {
        Ok(self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT at FROM message_history WHERE account = ?1 AND chat = ?2 AND archive_id = ?3 LIMIT 1",
                params![account.as_str(), chat.as_str(), archive_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// How many messages others wrote in `chat` after the time `at`: what is unread
    /// when it was read up to then.
    pub fn incoming_after(&self, account: &BareJid, chat: &BareJid, at: i64) -> Result<usize, Error> {
        let count: i64 = self.db.lock().unwrap().query_row(
            "SELECT COUNT(*) FROM message_history WHERE account = ?1 AND chat = ?2 AND outgoing = 0 AND at > ?3",
            params![account.as_str(), chat.as_str(), at],
            |r| r.get(0),
        )?;
        Ok(count as usize)
    }

    /// Keeps `chat` in the list though no message of it is kept. A chat closed stays
    /// closed.
    pub fn keep_chat(&self, account: &BareJid, chat: &BareJid) -> Result<(), Error> {
        self.db.lock().unwrap().execute(
            "INSERT OR IGNORE INTO known_chats (account, chat) VALUES (?1, ?2)",
            params![account.as_str(), chat.as_str()],
        )?;
        Ok(())
    }

    /// The chats with history, and those kept without ([`Store::keep_chat`]) after them.
    pub fn chats(&self, account: &BareJid) -> Result<Vec<ChatSummary>, Error> {
        let db = self.db.lock().unwrap();
        let mut query = db.prepare(
            "SELECT chat, MAX(at) FROM (
                 SELECT chat, at FROM message_history WHERE account = ?1
                 UNION ALL SELECT chat, 0 FROM known_chats WHERE account = ?1
             ) GROUP BY chat ORDER BY MAX(at) DESC",
        )?;
        let rows = query.query_map([account.as_str()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut chats = Vec::new();
        for row in rows {
            let (chat, last_at) = row?;
            chats.push(ChatSummary {
                chat: parse_jid(&chat)?,
                last_at,
            });
        }
        Ok(chats)
    }

    /// Rooms entered, to enter again on start, with the nick used.
    pub fn rooms(&self, account: &BareJid) -> Result<Vec<(BareJid, String)>, Error> {
        let db = self.db.lock().unwrap();
        let mut query = db.prepare("SELECT room, nick FROM rooms WHERE account = ?1 ORDER BY room")?;
        let rows = query.query_map([account.as_str()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut rooms = Vec::new();
        for row in rows {
            let (room, nick) = row?;
            rooms.push((parse_jid(&room)?, nick));
        }
        Ok(rooms)
    }

    pub fn remember_room(&self, account: &BareJid, room: &BareJid, nick: &str) -> Result<(), Error> {
        self.db.lock().unwrap().execute(
            "INSERT OR REPLACE INTO rooms (account, room, nick) VALUES (?1, ?2, ?3)",
            params![account.as_str(), room.as_str(), nick],
        )?;
        Ok(())
    }

    pub fn forget_room(&self, account: &BareJid, room: &BareJid) -> Result<(), Error> {
        self.db.lock().unwrap().execute(
            "DELETE FROM rooms WHERE account = ?1 AND room = ?2",
            params![account.as_str(), room.as_str()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jid(text: &str) -> BareJid {
        text.parse().unwrap()
    }

    fn message(chat: &str, body: &str, at: i64) -> StoredMessage {
        StoredMessage {
            rowid: None,
            correction_id: None,
            chat: jid(chat),
            sender: jid("bob@example.org"),
            nick: None,
            outgoing: false,
            encrypted: true,
            body: body.into(),
            at,
            id: None,
            delivery: None,
            shared_file: false,
            reply_to: None,
            archive_id: None,
            untrusted: false,
            edited: false,
        }
    }

    #[test]
    fn corrections_restore_the_previous_version_and_scope_receipts_across_restarts() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("edits.db");
        let account = jid("me@example.org");
        let other = jid("other@example.org");
        let alice = jid("alice@example.org");
        let bob = jid("bob@example.org");
        let store = Store::open(&db).unwrap();
        let original = StoredMessage {
            id: Some("original".into()),
            outgoing: true,
            sender: account.clone(),
            delivery: Some(Delivery::Read),
            reply_to: Some("quoted".into()),
            shared_file: true,
            untrusted: true,
            ..message(alice.as_str(), "original body", 100)
        };
        let edit = StoredMessage {
            id: Some("edit".into()),
            body: "edited".into(),
            untrusted: false,
            encrypted: false,
            shared_file: false,
            reply_to: None,
            at: 101,
            delivery: Some(Delivery::Sent),
            ..original.clone()
        };
        for (owner, chat) in [(&account, &alice), (&other, &alice), (&account, &bob)] {
            store
                .save_message(
                    owner,
                    &StoredMessage {
                        chat: chat.clone(),
                        ..original.clone()
                    },
                )
                .unwrap();
            assert!(
                store
                    .correct_message_metadata(
                        owner,
                        "original",
                        &StoredMessage {
                            chat: chat.clone(),
                            ..edit.clone()
                        }
                    )
                    .unwrap()
            );
        }
        store.db.lock().unwrap().execute_batch("VACUUM").unwrap();
        drop(store);
        let store = Store::open(&db).unwrap();
        let get = |a, c| store.recent_messages(a, c, 1).unwrap().pop().unwrap();
        let sent = get(&account, &alice);
        assert!(sent.edited && !sent.untrusted && !sent.encrypted && !sent.shared_file);
        assert_eq!(
            (sent.at, sent.id.as_deref(), sent.correction_id.as_deref()),
            (100, Some("original"), Some("edit"))
        );
        assert_eq!(sent.reply_to, None);
        store
            .set_delivery_in(&account, &alice, "original", &Delivery::Read)
            .unwrap();
        assert_eq!(get(&account, &alice).delivery, Some(Delivery::Sent));
        store
            .set_delivery_in(&account, &alice, "edit", &Delivery::Read)
            .unwrap();
        assert_eq!(get(&account, &alice).delivery, Some(Delivery::Read));
        assert_eq!(get(&account, &bob).delivery, Some(Delivery::Sent));
        assert_eq!(get(&other, &alice).delivery, Some(Delivery::Sent));
        let next = StoredMessage {
            id: Some("latest".into()),
            body: "latest".into(),
            ..edit
        };
        assert!(
            store
                .correct_message_metadata(&account, "original", &next)
                .unwrap()
        );
        assert!(
            !store
                .rollback_correction(&account, "original", "edit", &original)
                .unwrap()
        );
        assert_eq!(get(&account, &alice).body, "latest");
        assert!(
            store
                .rollback_correction(&account, "original", "latest", &sent)
                .unwrap()
        );
        assert_eq!(get(&account, &alice), sent);
        assert!(
            store
                .rollback_correction(&account, "original", "edit", &original)
                .unwrap()
        );
        assert_eq!(
            get(&account, &alice),
            StoredMessage {
                rowid: sent.rowid,
                ..original
            }
        );
    }

    #[test]
    fn pages_and_unread_boundaries_are_stable_with_equal_seconds_and_new_traffic() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(&d.path().join("history.db")).unwrap();
        let me = jid("me@example.org");
        let peer = jid("bob@example.org");
        let save = |i: usize, activity| {
            store
                .save_history(
                    &me,
                    &StoredMessage {
                        id: Some(i.to_string()),
                        outgoing: i == 4,
                        ..message(peer.as_str(), &format!("строка {i}"), 100)
                    },
                    activity,
                )
                .unwrap()
        };
        save(1, false);
        save(2, false);
        let first = save(3, true);
        save(4, true);
        save(5, true);
        assert_eq!(store.restored_unread(&me, &peer).unwrap(), Some(2));
        assert_eq!(store.unread_start(&me, &peer, 2).unwrap(), Some((100, first)));
        let anchor = store.search(&me, &peer, "СТРОКА 3", 1).unwrap()[0].rowid.unwrap();
        save(6, true);
        let older = store.messages_before(&me, &peer, (100, anchor), 2).unwrap();
        let newer = store.messages_from(&me, &peer, (100, anchor), 3).unwrap();
        assert_eq!(
            older
                .iter()
                .chain(&newer)
                .map(|m| m.id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["1", "2", "3", "4", "5"]
        );
        store
            .read_locally(
                &me,
                &peer,
                &crate::ReadPoint {
                    rowid: Some(anchor),
                    at: 100,
                    id: None,
                    archive_id: None,
                    nick: None,
                    outgoing: false,
                },
            )
            .unwrap();
        assert_eq!(store.restored_unread(&me, &peer).unwrap(), Some(2));
    }

    #[test]
    fn room_read_positions_are_scoped_and_order_opaque_ids_by_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("positions.db")).unwrap();
        let me = jid("me@example.org");
        let other = jid("other@example.org");
        let room = jid("room@muc.example.org");
        let elsewhere = jid("elsewhere@muc.example.org");
        let ids: Vec<_> = (0..530).map(|i| format!("opaque-{}", 530 - i)).collect();
        for id in &ids {
            let mut msg = message(room.as_str(), "text", 100);
            msg.archive_id = Some(id.clone());
            store.save_message(&me, &msg).unwrap();
        }
        let mut msg = message(room.as_str(), "unrelated", 50);
        msg.archive_id = Some(ids[0].clone());
        store.save_message(&other, &msg).unwrap();
        msg.chat = elsewhere.clone();
        store.save_message(&me, &msg).unwrap();
        let mut query = ids.clone();
        query.push("unknown".into());
        let positions = store.room_message_positions(&me, &room, &query).unwrap();
        assert_eq!(positions.len(), ids.len());
        assert_eq!(positions[&ids[0]].0, 100);
        assert!(ids.windows(2).all(|ids| positions[&ids[0]] < positions[&ids[1]]));
        assert_eq!(
            store.room_message_positions(&other, &room, &ids).unwrap().len(),
            1
        );
        assert_eq!(
            store.room_message_positions(&me, &elsewhere, &ids).unwrap().len(),
            1
        );
        assert!(store.room_message_positions(&me, &room, &[]).unwrap().is_empty());
        let version: i64 = store
            .db
            .lock()
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(
            version, 17,
            "readers must not force an incompatible database upgrade"
        );
    }

    #[test]
    fn bridge_live_and_archive_copies_share_the_room_archive_id_in_both_orders() {
        for archive_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("history.db")).unwrap();
            let me = jid("me@example.org");
            let room = jid("#usue%irc.example.org@bridge.example.org");
            let mut live = message(room.as_str(), "same real message", 102);
            live.sender = jid("xff_%irc.example.org@bridge.example.org");
            live.nick = Some("xff_".into());
            live.encrypted = false;
            live.id = Some("live-id".into());
            live.archive_id = Some("room-id".into());
            let mut archived = live.clone();
            archived.sender = room.clone();
            archived.at = 100;
            archived.id = None;
            let (first, second) = if archive_first {
                (&archived, &live)
            } else {
                (&live, &archived)
            };
            store.save_message(&me, first).unwrap();
            store.save_message(&me, second).unwrap();
            let kept = store.recent_messages(&me, &room, 10).unwrap();
            assert_eq!(kept.len(), 1);
            assert_eq!(kept[0].id.as_deref(), Some("live-id"));
            let mut repeated = live.clone();
            repeated.id = Some("another-send".into());
            repeated.archive_id = Some("another-room-id".into());
            store.save_message(&me, &repeated).unwrap();
            assert_eq!(
                store.recent_messages(&me, &room, 10).unwrap().len(),
                2,
                "identical text with another archive ID is a real message"
            );
            store.save_message(&jid("other@example.org"), &live).unwrap();
            assert_eq!(
                store
                    .recent_messages(&jid("other@example.org"), &room, 10)
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[test]
    fn old_duplicate_rows_are_hidden_without_deleting_data_or_read_frontiers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        let store = Store::open(&path).unwrap();
        let me = jid("me@example.org");
        let room = jid("#usue%irc.example.org@bridge.example.org");
        // Model an older database: MAM omitted the ID, live used another sender and
        // a timestamp two seconds later. Both rows have the same trusted archive ID.
        for (sender, id, at) in [
            (room.as_str(), None, 100),
            ("xff_%irc.example.org@bridge.example.org", Some("live-id"), 102),
        ] {
            store.db.lock().unwrap().execute("INSERT INTO messages(account,chat,sender,nick,outgoing,encrypted,body,at,id,archive_id) VALUES(?1,?2,?3,'xff_',0,0,'same message',?4,?5,'room-id')",params![me.as_str(),room.as_str(),sender,at,id]).unwrap();
        }
        let bodies = store.recent_messages(&me, &room, 10).unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0].id.as_deref(), Some("live-id"));
        assert_eq!(store.older_messages(&me, &room, 0, 10).unwrap().len(), 1);
        assert_eq!(store.search(&me, &room, "same message", 10).unwrap().len(), 1);
        assert_eq!(store.incoming_after(&me, &room, 99).unwrap(), 1);
        let rowid: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row("SELECT MAX(rowid) FROM messages", [], |r| r.get(0))
            .unwrap();
        store
            .keep(&format!("read-local/{me}/{room}"), Some(&format!("102/{rowid}")))
            .unwrap();
        assert_eq!(store.unread_after_mark(&me, &room, None).unwrap(), Some(0));
        store
            .db
            .lock()
            .unwrap()
            .execute_batch(
                "DROP VIEW message_history; DROP INDEX messages_by_archive; PRAGMA user_version=16;",
            )
            .unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.recent_messages(&me, &room, 10).unwrap().len(), 1);
        assert_eq!(store.unread_after_mark(&me, &room, None).unwrap(), Some(0));
        let raw: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(raw, 2, "keep original data and rowids intact");
    }

    #[test]
    fn a_message_with_an_id_is_kept_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("omtalk.db")).unwrap();
        let me = jid("me@example.org");
        let named = StoredMessage {
            id: Some("x1".into()),
            ..message("bob@example.org", "привет", 1)
        };
        store.save_message(&me, &named).unwrap();
        store.save_message(&me, &named).unwrap();
        let unnamed = message("bob@example.org", "без id", 2);
        store.save_message(&me, &unnamed).unwrap();
        store.save_message(&me, &unnamed).unwrap();
        let bodies: Vec<String> = store
            .recent_messages(&me, &jid("bob@example.org"), 10)
            .unwrap()
            .into_iter()
            .map(|m| m.body)
            .collect();
        assert_eq!(
            bodies,
            ["привет", "без id", "без id"],
            "one with an id once; without, as they come"
        );
    }

    #[test]
    fn a_rooms_id_enriches_an_own_message_even_when_its_echo_has_no_body() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omtalk.db");
        let me = jid("me@example.org");
        let room = jid("team@muc.example.org");
        let own = StoredMessage {
            rowid: None,
            correction_id: None,
            sender: me.clone(),
            outgoing: true,
            id: Some("own-1".into()),
            ..message(room.as_str(), "https://example.org/cat.png", 1)
        };
        {
            let store = Store::open(&path).unwrap();
            store.save_message(&me, &own).unwrap();
            store.set_archive_id(&me, &room, "own-1", true, "room-1").unwrap();
            // The later send confirmation must not erase the echo's archive id.
            store.save_message(&me, &own).unwrap();
            // Nor may another account, chat or direction assign it.
            store
                .set_archive_id(&jid("other@example.org"), &room, "own-1", true, "wrong")
                .unwrap();
            store
                .set_archive_id(&me, &jid("else@muc.example.org"), "own-1", true, "wrong")
                .unwrap();
            store.set_archive_id(&me, &room, "own-1", false, "wrong").unwrap();
        }
        let store = Store::open(&path).unwrap();
        let kept = store.recent_messages(&me, &room, 10).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].body, own.body);
        assert_eq!(kept[0].archive_id.as_deref(), Some("room-1"));
        // A duplicate read from MAM also enriches an older row that lacked its id.
        let mut second = own.clone();
        second.id = Some("own-2".into());
        store.save_message(&me, &second).unwrap();
        second.archive_id = Some("room-2".into());
        store.save_message(&me, &second).unwrap();
        assert_eq!(
            store.recent_messages(&me, &room, 10).unwrap()[1]
                .archive_id
                .as_deref(),
            Some("room-2")
        );
    }

    #[test]
    fn a_reply_its_archive_id_and_an_untrusted_device_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omtalk.db");
        let me = jid("me@example.org");
        let reply = StoredMessage {
            reply_to: Some("orig-1".into()),
            archive_id: Some("arch-7".into()),
            untrusted: true,
            ..message("bob@example.org", "да", 1)
        };
        Store::open(&path).unwrap().save_message(&me, &reply).unwrap();
        let read = Store::open(&path)
            .unwrap()
            .recent_messages(&me, &jid("bob@example.org"), 10)
            .unwrap();
        assert_eq!(
            read,
            [StoredMessage {
                rowid: Some(1),
                ..reply
            }]
        );
    }

    #[test]
    fn a_correction_replaces_the_text_of_the_message_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("omtalk.db")).unwrap();
        let me = jid("me@example.org");
        let bob = jid("bob@example.org");
        let theirs = StoredMessage {
            id: Some("b1".into()),
            ..message("bob@example.org", "опечтака", 1)
        };
        store.save_message(&me, &theirs).unwrap();
        assert!(
            !store.correct_message(&me, &bob, "b1", true, "x").unwrap(),
            "not one's own"
        );
        assert!(!store.correct_message(&me, &bob, "zz", false, "x").unwrap());
        assert!(store.correct_message(&me, &bob, "b1", false, "опечатка").unwrap());
        let kept = &store.recent_messages(&me, &bob, 10).unwrap()[0];
        assert_eq!((kept.body.as_str(), kept.edited), ("опечатка", true));
    }

    #[test]
    fn room_corrections_match_the_original_occupant() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("omtalk.db")).unwrap();
        let me = jid("me@example.org");
        let room = jid("team@muc.example.org");
        for (nick, at) in [("anna", 1), ("bob", 2)] {
            let line = StoredMessage {
                id: Some("42".into()),
                nick: Some(nick.into()),
                sender: jid(&format!("{nick}@example.org")),
                chat: room.clone(),
                ..message("team@muc.example.org", nick, at)
            };
            store.save_message(&me, &line).unwrap();
        }
        for wrong in [None, Some("carol")] {
            assert!(
                !store
                    .correct_message_from(&me, &room, "42", false, wrong, "edit")
                    .unwrap()
            );
        }
        assert!(
            store
                .correct_message_from(&me, &room, "42", false, Some("bob"), "edited by Bob")
                .unwrap()
        );
        let rows = store.recent_messages(&me, &room, 10).unwrap();
        assert_eq!(
            rows.iter().map(|l| l.body.as_str()).collect::<Vec<_>>(),
            ["anna", "edited by Bob"]
        );
    }

    #[test]
    fn own_messages_keep_how_far_they_got() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("omtalk.db")).unwrap();
        let me = jid("me@example.org");
        let own = StoredMessage {
            rowid: None,
            correction_id: None,
            sender: me.clone(),
            outgoing: true,
            id: Some("m1".into()),
            delivery: Some(Delivery::Sent),
            ..message("bob@example.org", "привет", 1)
        };
        store.save_message(&me, &own).unwrap();
        store
            .save_message(
                &me,
                &StoredMessage {
                    id: Some("m2".into()),
                    ..own.clone()
                },
            )
            .unwrap();
        let state = |id: &str| {
            store
                .recent_messages(&me, &jid("bob@example.org"), 10)
                .unwrap()
                .into_iter()
                .find(|m| m.id.as_deref() == Some(id))
                .unwrap()
                .delivery
        };
        store.set_delivery(&me, "m1", &Delivery::Read).unwrap();
        store.set_delivery(&me, "m1", &Delivery::Delivered).unwrap();
        assert_eq!(
            state("m1"),
            Some(Delivery::Read),
            "a late receipt does not undo the read marker"
        );
        store
            .set_delivery(&me, "m2", &Delivery::Failed("отказано".into()))
            .unwrap();
        store.set_delivery(&me, "m2", &Delivery::Read).unwrap();
        assert_eq!(
            state("m2"),
            Some(Delivery::Failed("отказано".into())),
            "a failure stays"
        );
    }

    #[test]
    fn read_up_to_a_message_reads_the_ones_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("omtalk.db")).unwrap();
        let (me, bob) = (jid("me@example.org"), jid("bob@example.org"));
        for (id, at, delivery) in [
            ("m1", 1, Delivery::Sent),
            ("m2", 2, Delivery::Delivered),
            ("m3", 3, Delivery::Failed("отказано".into())),
            ("m4", 4, Delivery::Sent),
            ("m5", 5, Delivery::Sent),
        ] {
            let own = StoredMessage {
                rowid: None,
                correction_id: None,
                sender: me.clone(),
                outgoing: true,
                id: Some(id.into()),
                delivery: Some(delivery),
                ..message("bob@example.org", "привет", at)
            };
            store.save_message(&me, &own).unwrap();
        }
        store.set_delivery_in(&me, &bob, "m4", &Delivery::Read).unwrap();
        store.set_read_up_to(&me, &bob, "m4").unwrap();
        let states: Vec<_> = store
            .recent_messages(&me, &bob, 10)
            .unwrap()
            .into_iter()
            .map(|m| m.delivery)
            .collect();
        assert_eq!(
            states,
            [
                Some(Delivery::Read),
                Some(Delivery::Read),
                Some(Delivery::Failed("отказано".into())),
                Some(Delivery::Read),
                Some(Delivery::Sent),
            ]
        );
    }

    #[test]
    fn what_is_unread_after_a_read_mark_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("omtalk.db")).unwrap();
        let (me, bob) = (jid("me@example.org"), jid("bob@example.org"));
        for (body, at, archive, outgoing) in [
            ("а", 10, "A1", false),
            ("б", 20, "A2", false),
            ("я", 25, "A3", true),
            ("в", 30, "A4", false),
        ] {
            let m = StoredMessage {
                archive_id: Some(archive.into()),
                outgoing,
                ..message("bob@example.org", body, at)
            };
            store.save_message(&me, &m).unwrap();
        }
        assert_eq!(store.archive_time(&me, &bob, "A2").unwrap(), Some(20));
        assert_eq!(store.archive_time(&me, &bob, "nope").unwrap(), None);
        assert_eq!(
            store.incoming_after(&me, &bob, 20).unwrap(),
            1,
            "only others' after it"
        );
        assert_eq!(store.incoming_after(&me, &bob, 0).unwrap(), 3);
    }

    #[test]
    fn a_search_finds_words_whatever_their_case_and_shows_from_there() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("omtalk.db")).unwrap();
        let (me, bob) = (jid("me@example.org"), jid("bob@example.org"));
        for (body, at) in [
            ("Встреча в пять", 10),
            ("обед", 20),
            ("встреча перенесена", 30),
            ("ок", 40),
        ] {
            store
                .save_message(&me, &message("bob@example.org", body, at))
                .unwrap();
        }
        let found: Vec<_> = store
            .search(&me, &bob, "ВСТРЕЧА", 10)
            .unwrap()
            .into_iter()
            .map(|m| m.at)
            .collect();
        assert_eq!(found, [30, 10], "newest first, any case");
        assert_eq!(store.search(&me, &bob, "встреча", 1).unwrap().len(), 1);
        let from: Vec<_> = store
            .messages_since(&me, &bob, 20, 10)
            .unwrap()
            .into_iter()
            .map(|m| m.body)
            .collect();
        assert_eq!(from, ["обед", "встреча перенесена", "ок"]);
    }

    #[test]
    fn a_chat_kept_without_messages_is_listed_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omtalk.db");
        let me = jid("me@example.org");
        {
            let store = Store::open(&path).unwrap();
            store.keep_chat(&me, &jid("alice@example.org")).unwrap();
            store.keep_chat(&me, &jid("bob@example.org")).unwrap();
            store.keep_chat(&me, &jid("bob@example.org")).unwrap();
            store
                .save_message(&me, &message("bob@example.org", "привет", 5))
                .unwrap();
        }
        let chats: Vec<BareJid> = Store::open(&path)
            .unwrap()
            .chats(&me)
            .unwrap()
            .into_iter()
            .map(|c| c.chat)
            .collect();
        assert_eq!(
            chats,
            [jid("bob@example.org"), jid("alice@example.org")],
            "once each, those with history first"
        );
        assert!(
            Store::open(&path)
                .unwrap()
                .chats(&jid("other@example.org"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn history_comes_back_per_account_and_chat_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("omtalk.db")).unwrap();
        let me = jid("me@example.org");
        let other_account = jid("work@example.org");
        for (body, at) in [("один", 10), ("два", 20), ("три", 30)] {
            store
                .save_message(&me, &message("bob@example.org", body, at))
                .unwrap();
        }
        store
            .save_message(&me, &message("room@muc.example.org", "в комнате", 25))
            .unwrap();
        store
            .save_message(&other_account, &message("bob@example.org", "с работы", 40))
            .unwrap();

        let last_two: Vec<_> = store
            .recent_messages(&me, &jid("bob@example.org"), 2)
            .unwrap()
            .into_iter()
            .map(|m| m.body)
            .collect();
        assert_eq!(last_two, ["два", "три"], "the newest ones, shown oldest first");
        let chats: Vec<_> = store
            .chats(&me)
            .unwrap()
            .into_iter()
            .map(|c| c.chat.to_string())
            .collect();
        assert_eq!(
            chats,
            ["bob@example.org", "room@muc.example.org"],
            "by last activity; other accounts apart"
        );
    }

    #[test]
    fn rooms_are_remembered_and_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("omtalk.db")).unwrap();
        let me = jid("me@example.org");
        store.remember_room(&me, &jid("a@muc.example.org"), "me").unwrap();
        store.remember_room(&me, &jid("b@muc.example.org"), "me").unwrap();
        store
            .remember_room(&me, &jid("a@muc.example.org"), "other nick")
            .unwrap();
        store.forget_room(&me, &jid("b@muc.example.org")).unwrap();
        assert_eq!(
            store.rooms(&me).unwrap(),
            [(jid("a@muc.example.org"), "other nick".to_owned())]
        );
    }
}
