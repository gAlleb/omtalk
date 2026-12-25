//! First page of a room's history when a cursor write fails.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omemo::{DeviceId, OwnKeys, Session};
use omtalk_omemo::{Ephemeral, Omemo, Persist, PersistError, State};
use omtalk_testkit::{Device, stop_all};
use omtalk_xmpp::{Affiliation, BareJid};
use xmpp_parsers::message::{Lang, Message};

/// Keeps nothing, and fails to keep an archive position once, at the `fail_at`-th.
struct FailsOnce {
    saved: Mutex<Option<String>>,
    calls: AtomicUsize,
    fail_at: AtomicUsize,
}

impl Persist for FailsOnce {
    fn keys(&self, keys: &OwnKeys) -> Result<(), PersistError> {
        Ephemeral.keys(keys)
    }
    fn session(&self, j: &BareJid, d: DeviceId, s: &Session) -> Result<(), PersistError> {
        Ephemeral.session(j, d, s)
    }
    fn identity(&self, j: &BareJid, d: DeviceId, k: &[u8; 32]) -> Result<(), PersistError> {
        Ephemeral.identity(j, d, k)
    }
    fn archive_position(&self, a: &BareJid, id: &str) -> Result<(), PersistError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == self.fail_at.load(Ordering::SeqCst) {
            return Err(PersistError("disk full, once".into()));
        }
        *self.saved.lock().unwrap() = Some(id.to_owned());
        Ephemeral.archive_position(a, id)
    }
    fn forget_archive_position(&self, a: &BareJid) -> Result<(), PersistError> {
        Ephemeral.forget_archive_position(a)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn audit_first_room_page() {
    let persist = Arc::new(FailsOnce {
        saved: Mutex::default(),
        calls: AtomicUsize::new(0),
        fail_at: AtomicUsize::new(usize::MAX),
    });
    let (writer, reader) = tokio::join!(
        Device::start("u87"),
        Device::start_with("u88", State::new(OwnKeys::generate(0).unwrap()), persist.clone())
    );
    let room: BareJid = format!("pages-{}@muc.localhost", writer.omemo.device_id())
        .parse()
        .unwrap();
    writer.account.join(&room, "writer").await.unwrap();
    writer.account.make_private(&room).await.unwrap();
    writer
        .account
        .set_affiliation(&room, &reader.jid, Affiliation::Member)
        .await
        .unwrap();
    for i in 0..10 {
        let message =
            Message::groupchat(Some(room.clone().into())).with_body(Lang::default(), format!("m{i:03}"));
        writer.account.send(message).await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(1)).await;

    // The first page in this room fails at the third cursor write.
    let calls = persist.calls.load(Ordering::SeqCst);
    persist.fail_at.store(calls + 3, Ordering::SeqCst);
    reader.account.join(&room, "reader").await.unwrap();
    let mut seen = Vec::new();
    let first = reader
        .omemo
        .catch_up_room_each(&room, |m| seen.extend(m.text))
        .await;
    assert!(
        first.is_err(),
        "the failure shows: {} read, {} positions kept",
        seen.len(),
        persist.calls.load(Ordering::SeqCst) - calls
    );
    assert!(seen.starts_with(&["m000".to_owned(), "m001".to_owned()]));
    // Read again: on from where it was kept, nothing missing.
    let again = reader
        .omemo
        .catch_up_room_each(&room, |m| seen.extend(m.text))
        .await;
    assert!(again.is_ok(), "{again:?}");
    let wanted: Vec<String> = (0..10).map(|i| format!("m{i:03}")).collect();
    seen.dedup(); // The cursor write failed after the successful delivery.
    assert_eq!(seen, wanted);

    // Every possible failed history write on the first page. Start a new
    // reader from the durable position, exactly as after a process restart.
    for fail_at in 0..10 {
        let disk = Arc::new(FailsOnce {
            calls: AtomicUsize::new(0),
            fail_at: AtomicUsize::new(usize::MAX),
            saved: Mutex::default(),
        });
        let restart = || {
            let mut state = State::new(OwnKeys::generate(0).unwrap());
            if let Some(position) = disk.saved.lock().unwrap().clone() {
                state.archive_positions.insert(room.clone(), position);
            }
            Omemo::persisting(reader.account.clone(), state, disk.clone())
        };
        let mut history = Vec::new();
        let first = restart()
            .catch_up_archive(
                Some(&room),
                |message| {
                    if history.len() == fail_at {
                        return Err(PersistError("could not save message".into()));
                    }
                    history.extend(message.text);
                    Ok(())
                },
                |_, _| {},
                |_| {},
            )
            .await;
        assert!(first.is_err());
        assert_eq!(history, wanted[..fail_at]);
        restart()
            .catch_up_room_each(&room, |message| history.extend(message.text))
            .await
            .unwrap();
        assert_eq!(history, wanted, "write {fail_at}");
    }
    stop_all([writer, reader]).await;
}
