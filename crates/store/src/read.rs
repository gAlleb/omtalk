//! The local read frontier also covers messages with no room/archive stanza-id.
//! Server synchronization is additional: an old or missing server mark cannot unread
//! what was already displayed here, even after a restart.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{BareJid, Error, Store};

#[derive(Clone, Debug)]
pub struct ReadPoint {
    pub rowid: Option<i64>,
    pub nick: Option<String>,
    pub at: i64,
    pub id: Option<String>,
    pub archive_id: Option<String>,
    pub outgoing: bool,
}

fn key(account: &BareJid, chat: &BareJid) -> String {
    format!("read-local/{account}/{chat}")
}

fn local(db: &Connection, account: &BareJid, chat: &BareJid) -> Result<Option<(i64, i64)>, Error> {
    let value: Option<String> = db
        .query_row(
            "SELECT value FROM kept WHERE key = ?1",
            [key(account, chat)],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.and_then(|v| {
        let (at, row) = v.split_once('/')?;
        Some((at.parse().ok()?, row.parse().ok()?))
    }))
}

/// No read frontier means this user has not opened the chat yet. Record
/// the first newly received row without retroactively marking old databases
/// or pages fetched while scrolling as unread.
pub(crate) fn first_unread(
    db: &Connection,
    account: &BareJid,
    chat: &BareJid,
    row: i64,
) -> Result<(), Error> {
    db.execute(
        "INSERT OR IGNORE INTO kept(key,value) SELECT ?1,?2 WHERE NOT EXISTS (SELECT 1 FROM kept WHERE key=?3)",
        params![format!("read-first/{account}/{chat}"), row.to_string(), key(account,chat)],
    )?;
    Ok(())
}

fn advance(db: &Connection, account: &BareJid, chat: &BareJid, cursor: (i64, i64)) -> Result<(), Error> {
    let previous = local(db, account, chat)?;
    if previous.is_none() {
        db.execute(
            "DELETE FROM kept WHERE key=?1",
            [format!("read-first/{account}/{chat}")],
        )?;
    }
    if previous.is_none_or(|old| cursor > old) {
        db.execute(
            "INSERT OR REPLACE INTO kept (key, value) VALUES (?1, ?2)",
            params![key(account, chat), format!("{}/{}", cursor.0, cursor.1)],
        )?;
    }
    Ok(())
}

impl Store {
    pub fn restored_unread(&self, account: &BareJid, chat: &BareJid) -> Result<Option<usize>, Error> {
        if let Some(count) = self.unread_after_mark(account, chat, None)? {
            return Ok(Some(count));
        }
        let db = self.db.lock().unwrap();
        let first = db
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM kept WHERE key=?1",
                [format!("read-first/{account}/{chat}")],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        let Some(first) = first else { return Ok(None) };
        let count = db.query_row(
            "SELECT COUNT(*) FROM message_history WHERE account=?1 AND chat=?2 AND outgoing=0 AND rowid>=?3
             AND at>=(SELECT at FROM messages WHERE rowid=?3)",
            params![account.as_str(), chat.as_str(), first],
            |r| r.get::<_, i64>(0),
        )?;
        Ok(Some(count as usize))
    }

    /// The archive ID outranks a reused client ID. A local row identifies
    /// loaded id-less messages precisely even within the same second.
    pub fn read_locally(&self, account: &BareJid, chat: &BareJid, point: &ReadPoint) -> Result<(), Error> {
        let db = self.db.lock().unwrap();
        let (condition, value) = if let Some(id) = point.archive_id.as_deref().filter(|s| !s.is_empty()) {
            ("archive_id=?4", rusqlite::types::Value::Text(id.into()))
        } else if let Some(row) = point.rowid {
            ("rowid=?4", rusqlite::types::Value::Integer(row))
        } else if let Some(id) = point.id.as_deref().filter(|s| !s.is_empty()) {
            (
                "id=?4 AND (outgoing=1 OR nick IS ?5)",
                rusqlite::types::Value::Text(id.into()),
            )
        } else {
            (
                "at=?4 AND (outgoing=1 OR nick IS ?5)",
                rusqlite::types::Value::Integer(point.at),
            )
        };
        let sql = format!(
            "SELECT at,rowid FROM message_history WHERE account=?1 AND chat=?2 AND outgoing=?3
             AND {condition} ORDER BY (at=?6) DESC, at DESC, rowid DESC LIMIT 1"
        );
        let cursor = db
            .query_row(
                &sql,
                params![
                    account.as_str(),
                    chat.as_str(),
                    point.outgoing,
                    value,
                    point.nick,
                    point.at
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some(cursor) = cursor {
            advance(&db, account, chat, cursor)?;
        }
        Ok(())
    }

    /// A known remote frontier is read here too, and may never be moved back by
    /// a delayed publication from another client.
    pub fn read_remotely(&self, account: &BareJid, chat: &BareJid, id: &str) -> Result<(), Error> {
        if id.is_empty() {
            return Ok(());
        }
        let db = self.db.lock().unwrap();
        let cursor = db.query_row(
            "SELECT at, rowid FROM message_history WHERE account = ?1 AND chat = ?2 AND archive_id = ?3 ORDER BY at DESC, rowid DESC LIMIT 1",
            params![account.as_str(), chat.as_str(), id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        if let Some(cursor) = cursor {
            advance(&db, account, chat, cursor)?;
        }
        Ok(())
    }

    /// Search the incoming suffix represented by an unread counter, including
    /// messages older than the UI's in-memory page. Stop on the first match.
    pub fn recent_incoming_match(
        &self,
        account: &BareJid,
        chat: &BareJid,
        count: usize,
        matches: impl Fn(&str) -> bool,
    ) -> Result<bool, Error> {
        let db = self.db.lock().unwrap();
        let mut query = db.prepare_cached(
            "SELECT body FROM message_history WHERE account = ?1 AND chat = ?2 AND outgoing = 0
             ORDER BY at DESC, rowid DESC LIMIT ?3",
        )?;
        let mut rows = query.query(params![account.as_str(), chat.as_str(), count as i64])?;
        while let Some(row) = rows.next()? {
            if matches(&row.get::<_, String>(0)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Unread after the later of the local read frontier and a known server marker.
    /// None means neither position is known here. No lexical ordering of opaque IDs.
    pub fn unread_after_mark(
        &self,
        account: &BareJid,
        chat: &BareJid,
        marker: Option<&str>,
    ) -> Result<Option<usize>, Error> {
        let db = self.db.lock().unwrap();
        let remote: Option<(i64, i64)> = match marker.filter(|id| !id.is_empty()) {
            Some(id) => db.query_row(
                "SELECT at, rowid FROM message_history WHERE account = ?1 AND chat = ?2 AND archive_id = ?3 ORDER BY at DESC, rowid DESC LIMIT 1",
                params![account.as_str(), chat.as_str(), id], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?,
            None => None,
        };
        let Some((at, row)) = local(&db, account, chat)?.max(remote) else {
            return Ok(None);
        };
        let count: i64 = db.query_row(
            "SELECT COUNT(*) FROM message_history WHERE account = ?1 AND chat = ?2 AND outgoing = 0 AND (at, rowid) > (?3, ?4)",
            params![account.as_str(), chat.as_str(), at, row], |r| r.get(0),
        )?;
        Ok(Some(count as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoredMessage;

    #[test]
    fn local_reads_cover_idless_messages_survive_restart_and_only_advance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omtalk.db");
        let me: BareJid = "me@example.org".parse().unwrap();
        let other: BareJid = "other@example.org".parse().unwrap();
        let chat: BareJid = "#test%irc.example.org@irc.example.org".parse().unwrap();
        let elsewhere: BareJid = "#other%irc.example.org@irc.example.org".parse().unwrap();
        let message = |id: &str, archive: Option<&str>| StoredMessage {
            rowid: None,
            correction_id: None,
            chat: chat.clone(),
            sender: "bob@example.org".parse().unwrap(),
            nick: Some("bob".into()),
            outgoing: false,
            encrypted: false,
            body: id.into(),
            at: 100,
            id: Some(id.into()),
            archive_id: archive.map(Into::into),
            delivery: None,
            shared_file: false,
            reply_to: None,
            untrusted: false,
            edited: false,
        };
        let point = |id: &str| ReadPoint {
            rowid: None,
            nick: Some("bob".into()),
            at: 100,
            id: Some(id.into()),
            archive_id: None,
            outgoing: false,
        };
        {
            let store = Store::open(&path).unwrap();
            for m in [
                message("old", Some("archive-old")),
                message("live-1", None),
                message("live-2", None),
            ] {
                store.save_message(&me, &m).unwrap();
            }
            // Do not mark newer data read just because a background task saved it.
            store.read_locally(&me, &chat, &point("live-1")).unwrap();
            assert_eq!(
                store.unread_after_mark(&me, &chat, Some("archive-old")).unwrap(),
                Some(1)
            );
            store.read_locally(&me, &chat, &point("live-2")).unwrap();
        }
        let store = Store::open(&path).unwrap();
        for marker in [None, Some("archive-old"), Some(""), Some("unknown")] {
            assert_eq!(store.unread_after_mark(&me, &chat, marker).unwrap(), Some(0));
        }
        store.read_locally(&me, &chat, &point("old")).unwrap();
        assert_eq!(store.unread_after_mark(&me, &chat, None).unwrap(), Some(0));
        assert_eq!(store.unread_after_mark(&other, &chat, None).unwrap(), None);
        assert_eq!(store.unread_after_mark(&me, &elsewhere, None).unwrap(), None);
        store
            .save_message(&me, &message("new", Some("archive-new")))
            .unwrap();
        assert_eq!(store.unread_after_mark(&me, &chat, None).unwrap(), Some(1));
        store.read_remotely(&me, &chat, "archive-new").unwrap();
        store.read_remotely(&me, &chat, "archive-old").unwrap();
        assert_eq!(
            store.unread_after_mark(&me, &chat, Some("archive-old")).unwrap(),
            Some(0)
        );
    }
}
