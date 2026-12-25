//! Regression scenarios at the boundary between the UI, storage and network.

use super::*;
use crate::config::Modifier;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
fn jid(name: &str) -> BareJid {
    format!("{name}@example.org").parse().unwrap()
}
fn me() -> BareJid {
    jid("me")
}
fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}
fn enter(app: &mut App) -> Vec<Action> {
    app.on_key(key(KeyCode::Enter))
}
fn type_in(app: &mut App, s: &str) -> Vec<Action> {
    for c in s.chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    enter(app)
}
fn fresh() -> App {
    let mut a = App::new(vec![me()], Modifier::Ctrl, 26, 30);
    let i = a.chat(&me(), &jid("alice"), ChatKind::Direct);
    a.select(i);
    a
}
pub(super) fn shared(dir: &tempfile::TempDir) -> Shared {
    let (tx, _) = mpsc::unbounded_channel();
    Shared {
        accounts: Default::default(),
        read_sync: Default::default(),
        cache: dir.path().join("cache"),
        viewer: String::new(),
        auto_download: false,
        image_links: false,
        avatars: Arc::new(false.into()),
        avatar_loads: Default::default(),
        room_read_support: Default::default(),
        store: Store::open(&dir.path().join("audit.db")).unwrap(),
        tx,
    }
}
fn incoming() -> Incoming {
    Incoming {
        peer: jid("bob"),
        sender: jid("bob"),
        nick: None,
        occupant_id: None,
        device: None,
        direction: Direction::Incoming,
        encrypted: true,
        text: Some("hello".into()),
        at: None,
        not_for_this_device: false,
        id: Some("42".into()),
        markable: false,
        archive_id: Some("a1".into()),
        untrusted: false,
        reply_to: None,
        replaces: None,
        shared_file: false,
    }
}
#[test]
fn malformed_remove() {
    let mut a = fresh();
    let act = type_in(&mut a, "/remove bob@");
    assert!(
        !act.iter().any(|e| matches!(e, Action::RemoveContact { .. })),
        "{:?}",
        act
    );
}
#[test]
fn wrong_chat_edit() {
    let mut a = fresh();
    type_in(&mut a, "private draft");
    type_in(&mut a, "/edit");
    let b = a.chat(&me(), &jid("bob"), ChatKind::Direct);
    a.chats[b].unread = 1;
    a.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(a.current().unwrap().jid, jid("bob"));
    let act = enter(&mut a);
    assert!(
        !act.iter()
            .any(|e| matches!(e,Action::Send{to,..} if to==&jid("bob"))),
        "{:?}",
        act
    );
}
#[test]
fn edit_literal() {
    let mut a = fresh();
    type_in(&mut a, "//remove");
    type_in(&mut a, "/edit");
    let act = enter(&mut a);
    assert!(
        act.iter()
            .any(|e| matches!(e, Action::Send { replace: Some(_), .. })),
        "{:?}",
        act
    );
}
#[test]
fn failed_edit() {
    let mut a = fresh();
    type_in(&mut a, "old");
    let id = a.chats[0].lines[0].id.clone().unwrap();
    a.delivery(&me(), &id, Delivery::Read);
    type_in(&mut a, "/edit");
    let act = type_in(&mut a, " extra");
    let id2 = act
        .iter()
        .find_map(|e| {
            if let Action::Send {
                id, replace: Some(_), ..
            } = e
            {
                Some(id)
            } else {
                None
            }
        })
        .unwrap();
    a.delivery(&me(), id2, Delivery::Failed("offline".into()));
    let l = &a.chats[0].lines[0];
    assert!(
        !(l.text == "old extra" && l.delivery == Some(Delivery::Read)),
        "{} {:?}",
        l.text,
        l.delivery
    );
}
#[test]
fn reopen_twice() {
    let mut a = fresh();
    a.push(
        0,
        Line::message(1, "alice".into(), "stored text".into(), true, false),
    );
    a.close_chat(0);
    let i = a.chat(&me(), &jid("alice"), ChatKind::Direct);
    let acts = a.open(i);
    assert!(
        acts.iter().any(|e| matches!(e, Action::History { .. })),
        "{:?}",
        acts
    );
}
#[test]
fn late_devices() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut a = fresh();
    let opening = a.chats[0].opening;
    a.close_chat(0);
    apply(
        &mut a,
        Msg::Devices {
            opening,
            account: me(),
            jid: jid("alice"),
            rows: vec![],
        },
        &s,
    );
    assert!(a.chats.is_empty(), "{} open chats", a.chats.len());
}
#[test]
fn wrong_keys() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut a = fresh();
    a.open_keys(Some(jid("alice")));
    let token = a.keys.as_ref().unwrap().token.clone();
    a.on_key(key(KeyCode::Esc));
    a.open_keys(Some(jid("bob")));
    let old = crate::keys::KeyRow {
        owner: jid("alice"),
        device: 5,
        fingerprint: Some("example".into()),
        trust: omtalk_omemo::Trust::Blind,
        this_device: false,
        seen: None,
    };
    apply(
        &mut a,
        Msg::Keys {
            token,
            account: me(),
            peer: Some(jid("alice")),
            rows: Ok(vec![old]),
        },
        &s,
    );
    let k = a.keys.as_ref().unwrap();
    assert_eq!(k.peer, Some(jid("bob")));
    assert!(
        k.rows.iter().all(|r| r.owner != jid("alice")),
        "{:?} {:?}",
        k.peer,
        k.rows
    );
}
#[test]
fn keys_reopened_for_same_peer_require_new_reply() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared(&dir);
    let mut a = fresh();
    let peer = Some(jid("alice"));
    a.open_keys(peer.clone());
    let old = a.keys.as_ref().unwrap().token.clone();
    a.on_key(key(KeyCode::Esc));
    a.open_keys(peer.clone());
    let current = a.keys.as_ref().unwrap().token.clone();
    let reply = |token, account| Msg::Keys {
        token,
        account,
        peer: peer.clone(),
        rows: Ok(Vec::new()),
    };
    apply(&mut a, reply(old, me()), &shared);
    apply(&mut a, reply(current.clone(), jid("other")), &shared);
    assert!(a.keys.as_ref().unwrap().loading);
    apply(&mut a, reply(current, me()), &shared);
    assert!(!a.keys.as_ref().unwrap().loading);
}

#[test]
fn carbon_edit() {
    let mut a = fresh();
    type_in(&mut a, "local");
    let m = Incoming {
        peer: jid("alice"),
        sender: me(),
        direction: Direction::Outgoing,
        text: Some("from phone".into()),
        ..incoming()
    };
    a.on_incoming(&me(), &m, 100);
    a.edit_last();
    assert_eq!(a.input, "from phone");
}
#[test]
fn corrected_metadata() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut a = fresh();
    let old = incoming();
    keep(&s, &me(), &old);
    a.on_incoming(&me(), &old, 100);
    let changed = Incoming {
        id: Some("43".into()),
        archive_id: Some("a2".into()),
        replaces: Some("42".into()),
        text: Some("updated".into()),
        encrypted: false,
        ..incoming()
    };
    assert!(keep(&s, &me(), &changed).1);
    assert!(a.correct(&me(), &changed));
    let m = s
        .store
        .recent_messages(&me(), &jid("bob"), 10)
        .unwrap()
        .pop()
        .unwrap();
    let l = &a.chats[1].lines[0];
    assert!(
        !m.encrypted && !l.encrypted,
        "{} stored encrypted={}, screen encrypted={}",
        m.body,
        m.encrypted,
        l.encrypted
    );
}
#[test]
fn corrected_preview() {
    let mut a = fresh();
    a.config_ui.image_links = true;
    let old = Incoming {
        text: Some("https://example.org/a.png".into()),
        ..incoming()
    };
    a.on_incoming(&me(), &old, 100);
    assert!(a.chats[1].lines[0].media.is_some());
    let changed = Incoming {
        replaces: Some("42".into()),
        text: Some("just text".into()),
        ..incoming()
    };
    assert!(a.correct(&me(), &changed));
    let l = &a.chats[1].lines[0];
    assert!(l.media.is_none(), "{} {:?}", l.text, l.media);
}
#[test]
fn unread_restart() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut a = fresh();
    let m = incoming();
    keep(&s, &me(), &m);
    a.on_incoming(&me(), &m, 100);
    flush_local_reads(&mut a, &s.store);
    assert_eq!(a.chats[1].unread, 1);
    drop(a);
    drop(s);
    let s = shared(&d);
    let mut b = App::new(vec![me()], Modifier::Ctrl, 26, 30);
    b.server_chat(&me());
    load_history(&mut b, &s.store, &[me()]);
    restore_local_unread(&mut b, &s.store, &me());
    let c = b.chats.iter().find(|c| c.jid == jid("bob")).unwrap();
    assert_eq!(c.lines.len(), 1);
    assert_eq!(c.unread, 1);
}
#[test]
fn receipt_after_close() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut a = fresh();
    save_own(
        &s,
        &me(),
        &jid("alice"),
        "sent",
        "42",
        Own {
            encrypted: true,
            delivery: Some(omtalk_store::Delivery::Sent),
            shared_file: false,
            reply_to: None,
            replaces: None,
        },
    );
    a.sending(0, "sent", true, "42", 100);
    a.delivery(&me(), "42", Delivery::Sent);
    a.close_chat(0);
    apply(
        &mut a,
        Msg::Marked {
            account: me(),
            from: jid("alice"),
            id: "42".into(),
            state: Delivery::Read,
        },
        &s,
    );
    let row = s
        .store
        .recent_messages(&me(), &jid("alice"), 1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(row.delivery, Some(omtalk_store::Delivery::Read));
}
#[test]
fn muc_same_id() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    for (i, nick) in ["alice", "bob"].into_iter().enumerate() {
        let m = Incoming {
            peer: jid("room"),
            sender: jid("room"),
            encrypted: false,
            nick: Some(nick.into()),
            text: Some(nick.into()),
            archive_id: Some(format!("a{i}")),
            ..incoming()
        };
        keep(&s, &me(), &m);
    }
    let rows = s.store.recent_messages(&me(), &jid("room"), 10).unwrap();
    assert_eq!(rows.len(), 2, "{:?}", rows);
}
#[test]
fn read_wrong_row() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    for (i, nick) in ["alice", "bob"].into_iter().enumerate() {
        let m = Incoming {
            peer: jid("room"),
            sender: jid(nick),
            nick: Some(nick.into()),
            at: Some(100 + i as i64),
            text: Some(nick.into()),
            archive_id: Some(format!("a{i}")),
            ..incoming()
        };
        keep(&s, &me(), &m);
    }
    let room = jid("room");
    assert_eq!(s.store.recent_messages(&me(), &room, 10).unwrap().len(), 2);
    s.store
        .read_locally(
            &me(),
            &room,
            &omtalk_store::ReadPoint {
                rowid: None,
                nick: Some("alice".into()),
                at: 100,
                id: Some("42".into()),
                archive_id: Some("a0".into()),
                outgoing: false,
            },
        )
        .unwrap();
    assert_eq!(s.store.unread_after_mark(&me(), &room, None).unwrap(), Some(1));
}
#[test]
fn settings_two_changes() {
    use crate::settings::{Written, write};
    let d = tempfile::tempdir().unwrap();
    for n in 0..20 {
        let path = d.path().join(format!("{n}.toml"));
        std::fs::write(&path, "[ui]\n").unwrap();
        let sync = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for k in ["avatars", "compact"] {
                let p = &path;
                let b = &sync;
                s.spawn(move || {
                    b.wait();
                    write(p, "ui", k, &Written::Bool(true)).unwrap();
                });
            }
        });
        let ui = crate::config::load(&path).unwrap().ui;
        assert!(
            ui.avatars && ui.compact,
            "round {n}: {:?}",
            std::fs::read_to_string(path)
        );
    }
}
#[tokio::test]
async fn old_search() {
    let d = tempfile::tempdir().unwrap();
    let mut s = shared(&d);
    let (tx, mut rx) = mpsc::unbounded_channel();
    s.tx = tx;
    let mut a = fresh();
    let peer = jid("bob");
    let i = a.chat(&me(), &peer, ChatKind::Direct);
    a.select(i);
    for n in 1..=6000 {
        let m = Incoming {
            id: Some(n.to_string()),
            archive_id: Some(format!("a{n}")),
            at: Some(n),
            text: Some(n.to_string()),
            ..incoming()
        };
        s.store
            .save_message(
                &me(),
                &StoredMessage {
                    rowid: None,
                    correction_id: None,
                    chat: peer.clone(),
                    sender: peer.clone(),
                    nick: None,
                    outgoing: false,
                    encrypted: false,
                    body: m.text.unwrap(),
                    at: n,
                    id: m.id,
                    delivery: None,
                    shared_file: false,
                    reply_to: None,
                    archive_id: m.archive_id,
                    untrusted: false,
                    edited: false,
                },
            )
            .unwrap();
    }
    // Exercise the runtime requests. Offsets measured from the newest message
    // are wrong once the result and the tail are more than one window apart.
    let hit = s
        .store
        .search(&me(), &peer, "101", 100)
        .unwrap()
        .into_iter()
        .find(|m| m.at == 101)
        .unwrap();
    perform(
        Action::Jump {
            opening: a.chats[i].opening,
            account: me(),
            chat: peer.clone(),
            room: false,
            at: hit.at,
            rowid: hit.rowid,
            unread: None,
        },
        s.clone(),
    )
    .await;
    apply(&mut a, rx.recv().await.unwrap(), &s);
    assert_eq!(a.chats[i].lines[0].at, 101);
    assert!(a.chats[i].has_newer);
    let mut pages = vec![];
    for _ in 0..2 {
        let action = a.ask_older().pop().unwrap();
        perform(action, s.clone()).await;
        apply(&mut a, rx.recv().await.unwrap(), &s);
        let page = &a.chats[i].lines[..OLDER_PAGE];
        pages.push((page[0].at, page.last().unwrap().at));
    }
    assert_eq!(pages, [(51, 100), (1, 50)]);
    a.chats[i].scroll = 0;
    let next = a.on_key(key(KeyCode::PageDown)).pop().unwrap();
    perform(next, s.clone()).await;
    apply(&mut a, rx.recv().await.unwrap(), &s);
    assert_eq!(
        a.chats[i].lines.last().unwrap().at,
        100 + (JUMP_LIMIT + OLDER_PAGE) as i64
    );
    assert!(a.chats[i].has_newer);
    let end = a.on_key(key(KeyCode::End)).pop().unwrap();
    perform(end, s.clone()).await;
    apply(&mut a, rx.recv().await.unwrap(), &s);
    assert_eq!(a.chats[i].lines.last().unwrap().at, 6000);
    assert!(!a.chats[i].has_newer);
    assert_eq!(a.chats[i].scroll, 0);
}
#[test]
fn paste_into_settings() {
    let mut a = fresh();
    a.open_settings();
    let settings = a.settings.as_mut().unwrap();
    settings.cursor = settings.rows.iter().position(|r| r.key == "viewer").unwrap();
    a.on_key(key(KeyCode::Enter));
    assert!(a.settings.as_ref().unwrap().editing.is_some());
    a.on_paste("my-viewer");
    assert_eq!(a.input, "");
    assert!(a.settings.unwrap().editing.unwrap().0.ends_with("my-viewer"));
}
#[test]
fn late_clipboard() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut a = fresh();
    let target = PasteTarget::capture(&a);
    let j = a.chat(&me(), &jid("bob"), ChatKind::Direct);
    a.select(j);
    a.input = "draft in B".into();
    apply(&mut a, Msg::Offer(target, "x.png".into()), &s);
    assert_eq!(a.input, "draft in B");
}
#[test]
fn closed_selection() {
    let mut a = App::new(vec![me(), jid("work")], Modifier::Ctrl, 26, 30);
    let x = a.chat(&me(), &jid("alice"), ChatKind::Direct);
    let y = a.chat(&jid("work"), &jid("bob"), ChatKind::Direct);
    a.select(x);
    a.chats[y].unread = 3;
    a.close_chat(x);
    let visible = &a.current().unwrap().account;
    assert_eq!(
        Some(visible),
        a.account_for().as_ref(),
        "still unread: {}",
        a.current().unwrap().unread
    );
}
#[tokio::test]
async fn long_unread_opens_at_the_first_unread_then_end_includes_live_messages() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = shared(&dir);
    let (tx, mut rx) = mpsc::unbounded_channel();
    s.tx = tx;
    let mut a = fresh();
    let peer = jid("bob");
    let i = a.chat(&me(), &peer, ChatKind::Direct);
    for t in 1..=501 {
        let message = Incoming {
            id: Some(t.to_string()),
            archive_id: Some(format!("a{t}")),
            at: Some(t),
            ..incoming()
        };
        try_keep(&s, &me(), &message, t > 1).unwrap();
    }
    a.chats[i].lines = stored_lines(
        &s.store,
        &me(),
        s.store.recent_messages(&me(), &peer, HISTORY).unwrap(),
    );
    a.chats[i].unread = 500;
    let jump = a
        .select(i)
        .into_iter()
        .find(|a| matches!(a, Action::Jump { .. }))
        .unwrap();
    assert_eq!(a.chats[i].unread_page, UnreadPage::Loading);
    perform(jump, s.clone()).await;
    apply(&mut a, rx.recv().await.unwrap(), &s);
    assert_eq!(a.chats[i].lines[0].at, 2);
    assert_eq!(a.chats[i].new_since, Some(2));
    assert!(a.chats[i].has_newer && a.chats[i].unread_page == UnreadPage::Idle);
    let live = Incoming {
        id: Some("latest".into()),
        archive_id: Some("latest-id".into()),
        at: Some(502),
        ..incoming()
    };
    deliver(&s, &me(), live);
    apply(&mut a, rx.recv().await.unwrap(), &s);
    assert_eq!(a.chats[i].lines.last().unwrap().at, 1 + HISTORY as i64);
    assert_eq!(a.chats[i].unread, 501);
    let end = a.on_key(key(KeyCode::End)).pop().unwrap();
    perform(end, s.clone()).await;
    apply(&mut a, rx.recv().await.unwrap(), &s);
    assert_eq!(a.chats[i].lines.last().unwrap().at, 502);
    a.read_if_visible(i);
    flush_local_reads(&mut a, &s.store);
    assert_eq!(s.store.restored_unread(&me(), &peer).unwrap(), Some(0));
}

#[test]
fn long_unread() {
    let dir = tempfile::tempdir().unwrap();
    let s = shared(&dir);
    let mut a = fresh();
    let i = a.chat(&me(), &jid("bob"), ChatKind::Direct);
    for t in 201..501 {
        a.push(i, Line::message(t, "bob".into(), "hello".into(), true, false));
    }
    a.chats[i].unread = 500;
    assert!(a.select(i).iter().any(|act| matches!(
        act,
        Action::Jump {
            unread: Some(500),
            ..
        }
    )));
    let opening = a.chats[i].opening;
    apply(
        &mut a,
        Msg::PageError {
            request: HistoryRequest::FirstUnread,
            opening,
            account: me(),
            chat: jid("bob"),
            reason: "I/O".into(),
        },
        &s,
    );
    assert!(a.read_if_visible(i).is_empty());
    assert_eq!(a.chats[i].unread, 500);
    assert!(a.select(i).iter().any(|act| matches!(
        act,
        Action::Jump {
            unread: Some(500),
            ..
        }
    )));
    // End cancels an outstanding retry even when the editor has focus.
    a.focus = crate::app::Focus::Input;
    a.on_key(key(KeyCode::End));
    apply(
        &mut a,
        Msg::Jumped {
            opening,
            account: me(),
            chat: jid("bob"),
            lines: vec![],
            at: 1,
            has_newer: true,
            unread: true,
        },
        &s,
    );
    assert_eq!(a.chats[i].lines.last().unwrap().at, 500);
    assert!(!a.chats[i].has_newer);
    a.read_if_visible(i);
    assert_eq!(a.chats[i].unread, 0);
}

#[test]
fn refusal_errors_are_not_success_notices() {
    let success = refusal_notice(Ok(()));
    let queued = refusal_notice(Err(omtalk_xmpp::Error::Queued));
    let failed = refusal_notice(Err(omtalk_xmpp::Error::Stopped));
    assert_ne!(queued, success);
    assert_ne!(failed, success);
    assert_ne!(queued, failed);
}

#[cfg(feature = "insecure-tcp")]
#[tokio::test(flavor = "multi_thread")]
async fn audit_prosody_room() {
    use omtalk_xmpp::Affiliation;
    let d = tempfile::tempdir().unwrap();
    let mut s = shared(&d);
    let mut cfg = AccountConfig::new("u86@localhost".parse().unwrap(), "test");
    cfg.server = Server::Plaintext {
        addr: "127.0.0.1:15222".into(),
    };
    let (mut accounts, mut events) = Accounts::new();
    let acc = accounts.add(cfg).await;
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while !matches!(events.recv().await.unwrap().event, Event::Online { .. }) {}
    })
    .await
    .unwrap();
    let own = acc.jid().clone();
    let room: BareJid = format!("audit-{}@muc.localhost", receipts::new_id())
        .parse()
        .unwrap();
    let omemo = Arc::new(Omemo::new(acc.clone(), State::new(OwnKeys::generate(0).unwrap())));
    s.accounts.insert(own.clone(), (acc.clone(), omemo));
    perform(
        Action::CreateRoom {
            account: own.clone(),
            room: room.clone(),
            name: Some("Original".into()),
            nick: Some("u86".into()),
        },
        s.clone(),
    )
    .await;
    assert!(acc.in_room(&room));
    assert_eq!(acc.room_name(&room).await.unwrap().as_deref(), Some("Original"));
    let admin: BareJid = format!("admin-{}@localhost", receipts::new_id()).parse().unwrap();
    let guest: BareJid = format!("guest-{}@localhost", receipts::new_id()).parse().unwrap();
    let banned: BareJid = format!("banned-{}@localhost", receipts::new_id())
        .parse()
        .unwrap();
    acc.set_affiliation(&room, &admin, Affiliation::Admin)
        .await
        .unwrap();
    acc.set_affiliation(&room, &banned, Affiliation::Outcast)
        .await
        .unwrap();
    for target in [&own, &admin, &guest, &guest] {
        invite(&acc, &room, target).await.unwrap();
    }
    assert!(invite(&acc, &room, &banned).await.is_err());
    for (kind, expected) in [
        (Affiliation::Owner, &own),
        (Affiliation::Admin, &admin),
        (Affiliation::Member, &guest),
        (Affiliation::Outcast, &banned),
    ] {
        assert!(acc.affiliated(&room, kind).await.unwrap().contains(expected));
    }

    // Clients sharing the account can have bookmark data omtalk does not display.
    let node = omtalk_xmpp::bookmarks::NODE;
    let raw = format!(
        "<conference xmlns='{node}' name='Saved' autojoin='true'>
        <nick>u86</nick><password>example</password>
        <extensions><x xmlns='urn:test'>keep</x></extensions></conference>"
    );
    acc.publish(
        node,
        Some(room.as_str()),
        raw.parse().unwrap(),
        omtalk_xmpp::Access::Owner,
    )
    .await
    .unwrap();
    // /nick and /leave are independent runtime actions. Neither update should
    // write the pre-change value of the other field back to the server.
    tokio::join!(
        perform(
            Action::Nick {
                account: own.clone(),
                room: room.clone(),
                nick: "u86-new".into()
            },
            s.clone()
        ),
        perform(
            Action::NoAutojoin {
                account: own.clone(),
                room: room.clone()
            },
            s.clone()
        ),
    );
    let bookmark = acc
        .items(&own, node)
        .await
        .unwrap()
        .into_iter()
        .find(|it| it.id.as_deref() == Some(room.as_str()))
        .unwrap()
        .payload;
    assert_eq!(bookmark.get_child("nick", node).unwrap().text(), "u86-new");
    assert_eq!(bookmark.get_child("password", node).unwrap().text(), "example");
    assert_eq!(
        bookmark
            .get_child("extensions", node)
            .unwrap()
            .get_child("x", "urn:test")
            .unwrap()
            .text(),
        "keep"
    );
    let mark = acc
        .bookmarks()
        .await
        .unwrap()
        .into_iter()
        .find(|it| it.room == room)
        .unwrap();
    assert_eq!(mark.name.as_deref(), Some("Saved"));
    assert!(!mark.autojoin);
    let mut cfg = acc.room_config(&room).await.unwrap();
    for (key, value) in [
        ("muc#roomconfig_membersonly", "0"),
        ("muc#roomconfig_whois", "moderators"),
    ] {
        cfg.fields
            .iter_mut()
            .find(|f| f.var.as_deref() == Some(key))
            .unwrap()
            .values = vec![value.to_string()];
    }
    acc.configure_room(&room, cfg).await.unwrap();
    let read_flags = |f: xmpp_parsers::data_forms::DataForm| {
        ["muc#roomconfig_membersonly", "muc#roomconfig_whois"].map(|key| {
            f.fields
                .iter()
                .find(|f| f.var.as_deref() == Some(key))
                .unwrap()
                .values
                .clone()
        })
    };
    let flags_before = read_flags(acc.room_config(&room).await.unwrap());
    eprintln!("Initial flags {flags_before:?}");
    let before = acc.room_name(&room).await.unwrap();
    assert_eq!(before.as_deref(), Some("Original"));
    acc.leave(&room, "u86-new").await.unwrap();
    perform(
        Action::CreateRoom {
            account: own.clone(),
            room: room.clone(),
            name: Some("Changed".into()),
            nick: Some("u86".into()),
        },
        s.clone(),
    )
    .await;
    let after = acc.room_name(&room).await.unwrap();
    let flags_after = read_flags(acc.room_config(&room).await.unwrap());
    assert!(!acc.in_room(&room));
    let visitor: BareJid = format!("visitor-{}@localhost", receipts::new_id())
        .parse()
        .unwrap();
    invite(&acc, &room, &visitor).await.unwrap();
    assert!(invite(&acc, &room, &banned).await.is_err());
    assert!(
        acc.affiliated(&room, Affiliation::Outcast)
            .await
            .unwrap()
            .contains(&banned)
    );
    assert!(
        !acc.affiliated(&room, Affiliation::Member)
            .await
            .unwrap()
            .contains(&visitor)
    );
    perform(
        Action::Invite {
            account: own.clone(),
            room: room.clone(),
            jid: admin.clone(),
        },
        s.clone(),
    )
    .await;
    let still_admin = acc
        .affiliated(&room, Affiliation::Admin)
        .await
        .unwrap()
        .contains(&admin);
    let now_member = acc
        .affiliated(&room, Affiliation::Member)
        .await
        .unwrap()
        .contains(&admin);
    acc.stop().await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    s.tx = tx;
    perform(
        Action::Refuse {
            account: own.clone(),
            jid: admin.clone(),
        },
        s,
    )
    .await;
    assert!(
        matches!(rx.recv().await, Some(Msg::Notice { account, chat: Some(target), text })
        if account == own && target == admin && text == refusal_notice(Err(omtalk_xmpp::Error::Stopped)))
    );
    eprintln!("room: {before:?} -> {after:?}; admin: {still_admin}, member: {now_member}");
    eprintln!("membership and JID visibility {flags_before:?} -> {flags_after:?}");
    assert!(before == after && still_admin && !now_member && flags_before == flags_after);
}
#[test]
fn late_service_form() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut a = fresh();
    let (mut old, _) = crate::services::Services::open(me(), jid("service1").into());
    old.listed(
        &jid("service1").into(),
        &None,
        Ok(Listing {
            commands: vec![omtalk_xmpp::services::ServiceItem {
                jid: jid("service1").into(),
                node: Some("hello".into()),
                name: None,
            }],
            ..Default::default()
        }),
    );
    let crate::services::Outcome::Request(Request::Execute { token, .. }, _) = old.enter() else {
        panic!("request a service command")
    };
    a.services = Some(old);
    a.close_services();
    let (new, _) = crate::services::Services::open(jid("work"), jid("service2").into());
    a.services = Some(new);
    let step = CommandStep {
        node: "hello".into(),
        session: Some("s1".into()),
        status: omtalk_xmpp::services::CommandStatus::Executing,
        form: None,
        notes: vec![],
        table: None,
        actions: vec![CommandAction::Complete],
        default_action: Some(CommandAction::Complete),
    };
    apply(
        &mut a,
        Msg::Stepped {
            token,
            account: me(),
            jid: jid("service1").into(),
            title: "old".into(),
            step: Ok(step),
        },
        &s,
    );
    let active = a.services.as_ref().unwrap();
    assert!(
        active.form.is_none(),
        "active={} stale response for={}",
        active.jid,
        active.form.as_ref().unwrap().jid
    );
}
#[test]
fn same_service_ignores_old_listing_and_other_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared(&dir);
    let mut a = fresh();
    let target: Jid = jid("service").into();
    let (_, Request::Browse { token: old, .. }) = crate::services::Services::open(me(), target.clone())
    else {
        unreachable!()
    };
    let (new, Request::Browse { token, .. }) = crate::services::Services::open(me(), target.clone()) else {
        unreachable!()
    };
    a.services = Some(new);
    let reply = |token, account| Msg::Listed {
        token,
        account,
        jid: target.clone(),
        node: None,
        listing: Ok(Listing::default()),
    };
    apply(&mut a, reply(old, me()), &shared);
    apply(&mut a, reply(token.clone(), jid("work")), &shared);
    assert!(a.services.as_ref().unwrap().loading);
    apply(&mut a, reply(token, me()), &shared);
    assert!(!a.services.as_ref().unwrap().loading);
}

#[test]
fn stale_roster() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut a = fresh();
    apply(
        &mut a,
        Msg::Names {
            account: me(),
            names: vec![(jid("bob"), Some("Bob".into()))],
            whole: true,
        },
        &s,
    );
    // A contact without a display name is still in the roster.
    apply(
        &mut a,
        Msg::Names {
            account: me(),
            names: vec![(jid("bob"), None)],
            whole: false,
        },
        &s,
    );
    assert!(a.contacts.contains(&(me(), jid("bob"))));
    apply(
        &mut a,
        Msg::RemovedContact {
            account: me(),
            jid: jid("bob"),
        },
        &s,
    );
    let targets = a.switch_targets();
    assert!(!targets.iter().any(|(_, j, _)| *j == jid("bob")), "{:?}", targets);
}
#[test]
fn read_without_focus() {
    let mut a = fresh();
    let i = a.chat(&me(), &jid("bob"), ChatKind::Direct);
    a.on_focus(false);
    a.push(i, Line::message(100, "bob".into(), "new".into(), true, false));
    assert_eq!(a.chats[i].unread, 1);
    a.select(i);
    assert_eq!(a.chats[i].unread, 1);
}
#[test]
fn scrolled_past_new() {
    let mut a = fresh();
    for n in 0..200 {
        a.push(
            0,
            Line::message(n, "alice".into(), format!("old {n}"), true, false),
        );
    }
    a.chats[0].scroll = 100;
    let m = Incoming {
        peer: jid("alice"),
        sender: jid("alice"),
        markable: true,
        ..incoming()
    };
    let acts = a.on_incoming(&me(), &m, 201);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 25)).unwrap();
    terminal
        .draw(|f| crate::view::draw(f, &mut a, &mut Pictures::new()))
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(!text.contains("hello"));
    let c = &a.chats[0];
    assert_eq!(c.unread, 1);
    assert!(!acts.iter().any(|a| matches!(a, Action::Displayed { .. })));
    a.chats[0].scroll = 0;
    assert!(
        matches!(a.read_if_visible(0).as_slice(), [Action::Displayed { marker: Some(id), .. }] if id == "42")
    );
    assert_eq!(a.chats[0].unread, 0);
    assert!(a.read_if_visible(0).is_empty());
}
#[test]
fn latest_downloaded_audio() {
    let mut a = fresh();
    for name in ["a.ogg", "b.ogg"] {
        let mut l = Line::message_sharing(
            100,
            "alice".into(),
            format!("https://example.org/{name}"),
            false,
            false,
            true,
        );
        l.media.as_mut().unwrap().state = if name == "a.ogg" {
            MediaState::Ready(name.into())
        } else {
            MediaState::Offered
        };
        a.push(0, l);
    }
    let acts = a.audio_command(None);
    assert!(!acts.is_empty(), "{}", a.status);
}

#[test]
fn edit_confirmation_belongs_to_the_new_version_and_only_the_right_peer() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared(&dir);
    let mut app = fresh();
    let account = me();
    let alice = jid("alice");
    let store = &shared.store;
    let original = "original-id";
    save_own(
        &shared,
        &account,
        &alice,
        "old",
        original,
        Own {
            encrypted: true,
            delivery: Some(omtalk_store::Delivery::Read),
            shared_file: false,
            reply_to: None,
            replaces: None,
        },
    );
    app.sending(0, "old", true, original, 100);
    app.delivery(&account, original, Delivery::Read);
    app.chats[0].omemo = false;
    let submit = |app: &mut App, text: &str| {
        app.edit_last();
        app.input = text.into();
        app.cursor = text.chars().count();
        enter(app)
            .into_iter()
            .find_map(|action| match action {
                Action::Send {
                    id,
                    replace: Some(parent),
                    ..
                } if parent == original => Some(id),
                _ => None,
            })
            .unwrap()
    };
    let latest = || {
        store
            .recent_messages(&account, &alice, 10)
            .unwrap()
            .pop()
            .unwrap()
    };
    let id = submit(&mut app, "one");
    apply(
        &mut app,
        Msg::Delivery {
            account: me(),
            id: id.clone(),
            state: Delivery::Queued,
        },
        &shared,
    );
    assert_eq!(latest().body, "old");
    apply(
        &mut app,
        Msg::Marked {
            account: me(),
            from: jid("other"),
            id: id.clone(),
            state: Delivery::Read,
        },
        &shared,
    );
    assert_eq!(latest().body, "old");
    assert_eq!(app.chats[0].lines[0].delivery, Some(Delivery::Queued));
    apply(
        &mut app,
        Msg::Marked {
            account: me(),
            from: alice.clone(),
            id: id.clone(),
            state: Delivery::Delivered,
        },
        &shared,
    );
    let row = latest();
    assert_eq!(row.body, "one");
    assert_eq!(row.id.as_deref(), Some(original));
    assert_eq!(row.correction_id.as_ref(), Some(&id));
    assert!(row.edited && !row.encrypted);
    assert_eq!(row.delivery, Some(omtalk_store::Delivery::Delivered));
    apply(
        &mut app,
        Msg::Marked {
            account: me(),
            from: alice.clone(),
            id: original.to_owned(),
            state: Delivery::Read,
        },
        &shared,
    );
    assert_eq!(latest().delivery, Some(omtalk_store::Delivery::Delivered));
    assert_eq!(app.chats[0].lines[0].delivery, Some(Delivery::Delivered));
    let attempt = submit(&mut app, "two");
    apply(
        &mut app,
        Msg::Delivery {
            account: me(),
            id: attempt,
            state: Delivery::Failed("offline".into()),
        },
        &shared,
    );
    assert_eq!(app.input, "two");
    assert!(app.editing.is_some());
    assert_eq!(app.chats[0].lines[0].text, "one");
    assert_eq!(latest().body, "one");
    app.close_chat(0);
    apply(
        &mut app,
        Msg::Marked {
            account: me(),
            from: alice.clone(),
            id,
            state: Delivery::Read,
        },
        &shared,
    );
    assert_eq!(latest().delivery, Some(omtalk_store::Delivery::Read));
}

#[test]
fn editing_and_reply_drafts_stay_with_each_account() {
    let home = me();
    let work = jid("office");
    let peer = jid("alice");
    let mut app = App::new(vec![home.clone(), work.clone()], Modifier::Ctrl, 26, 30);
    let first = app.chat(&home, &peer, ChatKind::Direct);
    let second = app.chat(&work, &peer, ChatKind::Direct);
    app.select(first);
    type_in(&mut app, "one");
    app.edit_last();
    app.cursor = 1;
    app.select(second);
    assert!(app.input.is_empty() && app.editing.is_none());
    type_in(&mut app, "two");
    app.reply_to(second, 0, None);
    app.on_paste("reply");
    app.select(first);
    assert!(app.replying.is_none());
    assert_eq!((app.input.as_str(), app.cursor), ("one", 1));
    assert!(app.editing.is_some());
    assert!(app.send_to(second, "changed".into()).is_empty());
    assert!(app.editing.is_some());
    app.select(second);
    assert_eq!(app.input, "reply");
    assert_eq!(app.replying.as_ref().unwrap().account, work);
    app.close_chat(second);
    assert_eq!(app.input, "changed");
    assert!(app.editing.is_some());
}

#[test]
fn stale_opening_cannot_restore_history_or_devices_into_reopened_chat() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut app = fresh();
    let before = app.chats[0].opening;
    app.close_chat(0);
    let i = app.chat(&me(), &jid("alice"), ChatKind::Direct);
    let current = app.chats[i].opening;
    let restore = |opening| Msg::Restored {
        opening,
        account: me(),
        chat: jid("alice"),
        lines: vec![Line::message(123, "Alice".into(), "history".into(), true, false)],
    };
    apply(&mut app, restore(before), &s);
    apply(
        &mut app,
        Msg::Devices {
            opening: before,
            account: me(),
            jid: jid("alice"),
            rows: vec![],
        },
        &s,
    );
    assert!(app.chats[i].lines.is_empty() && app.chats[i].devices.is_none());
    apply(&mut app, restore(current), &s);
    assert_eq!(app.chats[i].lines[0].text, "history");
}

#[test]
fn delayed_paste_never_replaces_typed_text_or_crosses_dialogs() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(&d);
    let mut app = fresh();
    let target = PasteTarget::capture(&app);
    app.on_key(key(KeyCode::Char('я')));
    apply(&mut app, Msg::Paste(target, "clipboard".into()), &s);
    assert_eq!(app.input, "я");
    app.save_file(d.path().join("test.png"));
    let target = PasteTarget::capture(&app);
    assert!(!target.allow_picture);
    app.on_key(key(KeyCode::Esc));
    apply(&mut app, Msg::Paste(target, "file path".into()), &s);
    assert_eq!(app.input, "я");
}

#[test]
fn malformed_or_extra_remove_arguments_are_never_executed() {
    for s in [
        "/remove abc@",
        "/remove abc@example.org extra",
        "/remove --account me@example.org abc@",
    ] {
        let mut app = fresh();
        assert!(
            !type_in(&mut app, s)
                .iter()
                .any(|a| matches!(a, Action::RemoveContact { .. }))
        );
        assert_eq!(app.input, s);
    }
}

#[test]
fn server_acked_edit_can_still_bounce_without_overwriting_a_newer_draft() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared(&dir);
    let mut app = fresh();
    save_own(
        &shared,
        &me(),
        &jid("alice"),
        "old",
        "original",
        Own {
            encrypted: true,
            delivery: Some(omtalk_store::Delivery::Read),
            shared_file: false,
            reply_to: None,
            replaces: None,
        },
    );
    app.sending(0, "old", true, "original", 100);
    app.delivery(&me(), "original", Delivery::Read);
    app.edit_last();
    let attempt = type_in(&mut app, " new")
        .into_iter()
        .find_map(|action| match action {
            Action::Send { id, .. } => Some(id),
            _ => None,
        })
        .unwrap();
    let latest = || {
        shared
            .store
            .recent_messages(&me(), &jid("alice"), 1)
            .unwrap()
            .pop()
            .unwrap()
    };
    apply(
        &mut app,
        Msg::Delivery {
            account: me(),
            id: attempt.clone(),
            state: Delivery::Sent,
        },
        &shared,
    );
    assert_eq!(latest().body, "old new");
    app.on_paste("my next message");
    apply(
        &mut app,
        Msg::Marked {
            account: me(),
            from: jid("alice"),
            id: attempt,
            state: Delivery::Failed("rejected".into()),
        },
        &shared,
    );
    let previous = latest();
    assert_eq!(previous.body, "old");
    assert_eq!(previous.delivery, Some(omtalk_store::Delivery::Read));
    assert!(!previous.edited);
    assert_eq!(app.current().unwrap().lines[0].text, "old");
    assert_eq!(app.input, "my next message");
    assert_eq!(app.sent.last().unwrap(), "old new");
}

#[test]
fn edit_never_silently_skips_the_last_outgoing_message() {
    let mut app = fresh();
    type_in(&mut app, "first");
    app.push(0, Line::message(200, "me".into(), "no id".into(), true, true));
    app.edit_last();
    assert!(app.editing.is_none());
    app.upload(0, "file.txt".into());
    app.edit_last();
    assert!(app.editing.is_none());
}
