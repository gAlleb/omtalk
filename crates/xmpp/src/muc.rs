//! Group chats (XEP-0045): what OMEMO in a room needs. A room must be members-only and
//! show real JIDs to everyone, so each member knows whose devices to encrypt for.

use xmpp_parsers::data_forms::{DataForm, DataFormType, Field};
use xmpp_parsers::jid::{BareJid, Jid};
use xmpp_parsers::minidom::Element;
use xmpp_parsers::minidom::rxml::xml_ncname;
use xmpp_parsers::muc::Muc;
use xmpp_parsers::muc::muc::History;
use xmpp_parsers::muc::user::{Affiliation, Role};
use xmpp_parsers::ns;
use xmpp_parsers::presence::{Presence, Type as PresenceType};
use xmpp_parsers::stanza_error::DefinedCondition;

use crate::{Account, Error, services::ServiceInfo};

const MUC_ADMIN: &str = "http://jabber.org/protocol/muc#admin";
const MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
const ROOM_CONFIG: &str = "http://jabber.org/protocol/muc#roomconfig";

/// The room's name and whether it bridges IRC, from the same disco response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomInfo {
    pub name: Option<String>,
    /// None when the response does not identify a conference service.
    pub irc: Option<bool>,
}

impl From<ServiceInfo> for RoomInfo {
    fn from(info: ServiceInfo) -> Self {
        let mut conferences = info.identities.into_iter().filter(|i| i.category == "conference");
        let first = conferences.next();
        let irc = first
            .as_ref()
            .map(|i| i.kind == "irc" || conferences.any(|i| i.kind == "irc"));
        Self {
            name: first.and_then(|i| i.name).filter(|n| !n.trim().is_empty()),
            irc,
        }
    }
}

/// Someone in a room, as their presence describes them.
#[derive(Debug, Clone, PartialEq)]
pub struct Occupant {
    pub room: BareJid,
    pub nick: String,
    /// Known in non-anonymous rooms only.
    pub real_jid: Option<BareJid>,
    pub affiliation: Affiliation,
    pub role: Role,
    /// Whether the presence is about one of our own sessions in the room.
    pub is_self: bool,
    /// `false` when they left.
    pub present: bool,
    /// Leaving under this nick to come back under another (status 303): the new one.
    pub new_nick: Option<String>,
    /// Their status: away, do not disturb…, and their words.
    pub status: crate::presence::OwnStatus,
}

/// A room's word about one of its occupants (`<x xmlns=muc#user>`), read leniently: a
/// gateway such as biboumi gives the real address without a resource, which the strict
/// parser refuses, dropping the occupant; Gajim takes it.
struct UserItem {
    affiliation: Affiliation,
    role: Role,
    jid: Option<BareJid>,
    nick: Option<String>,
    codes: Vec<u16>,
}

fn user_item(presence: &Presence) -> Option<UserItem> {
    let x = presence.payloads.iter().find(|p| p.is("x", ns::MUC_USER))?;
    let item = x.children().find(|c| c.is("item", ns::MUC_USER));
    // When two resources reunite under one nick, Prosody announces the old
    // nick's departure with an empty muc#user element. The from JID names it.
    if item.is_none() && presence.type_ != PresenceType::Unavailable {
        return None;
    }
    let attr = |name| item?.attr(name).map(str::to_owned);
    Some(UserItem {
        affiliation: attr(xml_ncname!("affiliation"))
            .and_then(|a| a.parse().ok())
            .unwrap_or(Affiliation::None),
        role: attr(xml_ncname!("role"))
            .and_then(|r| r.parse().ok())
            .unwrap_or(Role::None),
        jid: attr(xml_ncname!("jid"))
            .and_then(|j| j.parse::<Jid>().ok())
            .map(|j| j.to_bare()),
        nick: attr(xml_ncname!("nick")),
        codes: x
            .children()
            .filter(|c| c.is("status", ns::MUC_USER))
            .filter_map(|c| c.attr(xml_ncname!("code"))?.parse().ok())
            .collect(),
    })
}

/// Reads a presence from a room occupant; `None` for any other presence.
pub fn occupant(presence: &Presence) -> Option<Occupant> {
    let from = presence.from.as_ref()?.try_as_full().ok()?;
    let item = user_item(presence)?;
    Some(Occupant {
        room: from.to_bare(),
        nick: from.resource().to_string(),
        real_jid: item.jid.clone(),
        affiliation: item.affiliation.clone(),
        role: item.role.clone(),
        // 110: this presence is about oneself; 303: leaving for another nick.
        is_self: item.codes.contains(&110),
        present: presence.type_ != PresenceType::Unavailable,
        new_nick: item.codes.contains(&303).then(|| item.nick.clone()).flatten(),
        status: crate::presence::OwnStatus {
            show: presence.show.clone(),
            text: presence.statuses.values().next().cloned(),
        },
    })
}

/// The room may assign a different nick (210). Only 201 confirms a new room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    pub nick: String,
    pub created: bool,
}

/// Whether a presence from a room answers our entering it: our own presence back (status
/// 110) lets us in, an error presence refuses.
pub(crate) fn join_outcome(presence: &Presence) -> Option<(BareJid, Result<Joined, Error>)> {
    let room = presence.from.as_ref()?.to_bare();
    if presence.type_ == PresenceType::Error {
        let error = presence
            .payloads
            .iter()
            .find_map(|p| xmpp_parsers::stanza_error::StanzaError::try_from(p.clone()).ok())?;
        return Some((room, Err(Error::Stanza(Box::new(error)))));
    }
    // Under the nick the room gives, which a gateway may change (biboumi, status 210).
    let from = presence.from.as_ref()?.try_as_full().ok()?;
    let item = user_item(presence)?;
    if presence.type_ != PresenceType::None || !item.codes.contains(&110) {
        return None;
    }
    Some((
        room,
        Ok(Joined {
            nick: from.resource().to_string(),
            created: item.codes.contains(&201),
        }),
    ))
}

/// Whether one is still in a room, as the room says to a ping of one's own occupant
/// (XEP-0410).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InRoom {
    Yes,
    /// The room no longer has one: entered again, one gets what was missed.
    No,
    /// No telling (no answer, the room is gone, …): nothing to do now.
    Unknown,
}

impl Account {
    /// The rooms entered, with the nick each was entered under.
    pub fn rooms(&self) -> Vec<(BareJid, String)> {
        self.rooms_entered()
    }

    /// Asks `room` whether one is still in it (XEP-0410): a ping to one's own occupant
    /// there, which the room answers itself if one is not.
    pub async fn self_ping(&self, room: &BareJid) -> InRoom {
        let Some(nick) = self.nick_in(room) else {
            return InRoom::No;
        };
        let Ok(to) = room.with_resource_str(&nick) else {
            return InRoom::Unknown;
        };
        match self.get(Some(to.into()), xmpp_parsers::ping::Ping).await {
            Ok(_) => InRoom::Yes,
            Err(Error::Stanza(e)) => match e.defined_condition {
                // The client there answers no pings, but one is in.
                DefinedCondition::ServiceUnavailable | DefinedCondition::FeatureNotImplemented => InRoom::Yes,
                // Not an occupant (any more), or the nick is not one's.
                DefinedCondition::NotAcceptable | DefinedCondition::ItemNotFound => InRoom::No,
                _ => InRoom::Unknown,
            },
            Err(_) => InRoom::Unknown,
        }
    }

    /// Enters a room under `nick`, without the room's history (the archive has it), and
    /// returns once the room has let us in. A refusal comes back as `Error::Stanza`:
    /// The nick the room gave comes back: a gateway may change the one asked for.
    /// `registration-required` for a members-only room without an invitation,
    /// `conflict` for a nick in use, `forbidden` for a ban. Creates the room if it does
    /// not exist yet; configure it with [`Account::make_private`] right after.
    pub async fn join(&self, room: &BareJid, nick: &str) -> Result<String, Error> {
        self.join_with_outcome(room, nick).await.map(|entry| entry.nick)
    }

    /// Like `join`, also distinguishing creation from entry into an existing room.
    pub async fn join_with_outcome(&self, room: &BareJid, nick: &str) -> Result<Joined, Error> {
        let to = room
            .with_resource_str(nick)
            .map_err(|e| Error::Unexpected(e.to_string()))?;
        let muc = Muc::new().with_history(History::new().with_maxstanzas(0));
        // Counted in already: the room tells who is there before it confirms the entry.
        let was = self.nick_in(room);
        self.entered(room, Some(nick));
        // One's status goes in with one.
        let presence = self
            .status()
            .on(Presence::available())
            .with_to(to)
            .with_payload(muc);
        let joined = self.join_room(room.clone(), presence).await;
        match &joined {
            // In, under the nick the room gave.
            Ok(given) => self.entered(room, Some(&given.nick)),
            // Refused: out, or still in under the nick one had.
            Err(_) => self.entered(room, was.as_deref()),
        }
        joined
    }

    pub async fn leave(&self, room: &BareJid, nick: &str) -> Result<(), Error> {
        let to = room
            .with_resource_str(nick)
            .map_err(|e| Error::Unexpected(e.to_string()))?;
        self.entered(room, None);
        self.send(Presence::unavailable().with_to(to)).await
    }

    /// Configures a room we own for OMEMO: members-only, real JIDs visible to all,
    /// persistent.
    /// The account's server's room service (muc.example.org and the like), if it has one.
    pub async fn rooms_service(&self) -> Result<Option<BareJid>, Error> {
        let server: Jid = self.jid().domain().as_str().parse().expect("a domain is a JID");
        for item in self.disco_items(&server, None).await? {
            let Ok(info) = self.disco_info(&item.jid, None).await else {
                continue;
            };
            if info
                .identities
                .iter()
                .any(|i| i.category == "conference" && i.kind == "text")
            {
                return Ok(Some(item.jid.to_bare()));
            }
        }
        Ok(None)
    }

    /// Invites `jid` to the room directly (XEP-0249), as Gajim and Conversations do: the
    /// invitation goes to them, not through the room (Prosody refuses that kind with
    /// service-unavailable). Membership is the room's business: see
    /// [`Account::set_affiliation`].
    pub async fn invite(&self, room: &BareJid, jid: &BareJid) -> Result<(), Error> {
        let invite = Element::builder("x", "jabber:x:conference")
            .attr(xml_ncname!("jid").into(), room.as_str())
            .build();
        let mut message = xmpp_parsers::message::Message::new(Some(jid.clone().into()));
        message.payloads.push(invite);
        self.send(message).await
    }

    /// The room's own name (its disco#info identity), if it has one.
    pub async fn room_name(&self, room: &BareJid) -> Result<Option<String>, Error> {
        Ok(self.room_info(room).await?.name)
    }

    /// Reuses the room-name lookup; identifying an IRC gateway needs no extra query.
    pub async fn room_info(&self, room: &BareJid) -> Result<RoomInfo, Error> {
        Ok(self.disco_info(&room.clone().into(), None).await?.into())
    }

    /// Names the room, as its owner (muc#roomconfig_roomname).
    pub async fn set_room_name(&self, room: &BareJid, name: &str) -> Result<(), Error> {
        let form = DataForm::new(
            DataFormType::Submit,
            ROOM_CONFIG,
            vec![Field::text_single("muc#roomconfig_roomname", name)],
        );
        let query = Element::builder("query", MUC_OWNER)
            .append(Element::from(form))
            .build();
        self.set(Some(room.clone().into()), query).await.map(drop)
    }

    /// The complete configuration offered by this room's server.
    pub async fn room_config(&self, room: &BareJid) -> Result<DataForm, Error> {
        let answer = self
            .get(
                Some(room.clone().into()),
                Element::builder("query", MUC_OWNER).build(),
            )
            .await?
            .ok_or_else(|| Error::Unexpected("empty room configuration".into()))?;
        let form = answer
            .get_child("x", ns::DATA_FORMS)
            .ok_or_else(|| Error::Unexpected("missing room configuration form".into()))?;
        DataForm::try_from(form.clone()).map_err(|e| Error::Unexpected(e.to_string()))
    }

    pub async fn configure_room(&self, room: &BareJid, mut form: DataForm) -> Result<(), Error> {
        form.type_ = DataFormType::Submit;
        self.set(
            Some(room.clone().into()),
            Element::builder("query", MUC_OWNER)
                .append(Element::from(form))
                .build(),
        )
        .await
        .map(drop)
    }

    /// Roles concern a currently present nick; affiliations concern an account.
    pub async fn set_role(
        &self,
        room: &BareJid,
        nick: &str,
        role: Role,
        reason: Option<&str>,
    ) -> Result<(), Error> {
        let role = match role {
            Role::Moderator => "moderator",
            Role::Participant => "participant",
            Role::Visitor => "visitor",
            Role::None => "none",
        };
        let mut item = Element::builder("item", MUC_ADMIN)
            .attr(xml_ncname!("nick").into(), nick)
            .attr(xml_ncname!("role").into(), role);
        if let Some(reason) = reason.filter(|r| !r.is_empty()) {
            item = item.append(Element::builder("reason", MUC_ADMIN).append(reason).build());
        }
        self.set(
            Some(room.clone().into()),
            Element::builder("query", MUC_ADMIN).append(item.build()).build(),
        )
        .await
        .map(drop)
    }

    /// Sets the room's subject (its topic); the room tells everyone, and refuses if one
    /// may not.
    pub async fn set_subject(&self, room: &BareJid, subject: &str) -> Result<(), Error> {
        let mut message = xmpp_parsers::message::Message::groupchat(Some(room.clone().into()));
        message
            .subjects
            .insert(xmpp_parsers::message::Lang::default(), subject.to_owned());
        self.send(message).await
    }

    pub async fn make_private(&self, room: &BareJid) -> Result<(), Error> {
        self.make_private_named(room, None).await
    }

    /// [`Account::make_private`], naming the room too. A room just made stays locked
    /// until this is done.
    pub async fn make_private_named(&self, room: &BareJid, name: Option<&str>) -> Result<(), Error> {
        let mut fields = vec![
            Field::text_single("muc#roomconfig_membersonly", "1"),
            Field::text_single("muc#roomconfig_whois", "anyone"),
            Field::text_single("muc#roomconfig_persistentroom", "1"),
        ];
        if let Some(name) = name {
            fields.push(Field::text_single("muc#roomconfig_roomname", name));
        }
        let form = DataForm::new(DataFormType::Submit, ROOM_CONFIG, fields);
        let query = Element::builder("query", MUC_OWNER)
            .append(Element::from(form))
            .build();
        self.set(Some(room.clone().into()), query).await.map(drop)
    }

    pub async fn set_affiliation(
        &self,
        room: &BareJid,
        jid: &BareJid,
        affiliation: Affiliation,
    ) -> Result<(), Error> {
        let item = Element::builder("item", MUC_ADMIN)
            .attr(xml_ncname!("jid").into(), jid.as_str())
            .attr(xml_ncname!("affiliation").into(), affiliation_name(&affiliation))
            .build();
        let query = Element::builder("query", MUC_ADMIN).append(item).build();
        self.set(Some(room.clone().into()), query).await.map(drop)
    }

    /// The accounts holding `affiliation` in the room, whether present or not.
    pub async fn affiliated(&self, room: &BareJid, affiliation: Affiliation) -> Result<Vec<BareJid>, Error> {
        let item = Element::builder("item", MUC_ADMIN)
            .attr(xml_ncname!("affiliation").into(), affiliation_name(&affiliation))
            .build();
        let query = Element::builder("query", MUC_ADMIN).append(item).build();
        let answer = self
            .get(Some(Jid::from(room.clone())), query)
            .await?
            .ok_or_else(|| Error::Unexpected("empty affiliation list answer".into()))?;
        affiliation_list(&answer)
    }
}

/// A missing or unreadable address must not turn a partial answer into evidence
/// that an invitee has no existing privileges or ban.
fn affiliation_list(answer: &Element) -> Result<Vec<BareJid>, Error> {
    if !answer.is("query", MUC_ADMIN) {
        return Err(Error::Unexpected("invalid affiliation list".into()));
    }
    answer
        .children()
        .filter(|item| item.is("item", MUC_ADMIN))
        .map(|item| {
            item.attr(xml_ncname!("jid"))
                .and_then(|jid| jid.parse::<Jid>().ok())
                .map(|jid| jid.to_bare())
                .ok_or_else(|| Error::Unexpected("missing address in affiliation list".into()))
        })
        .collect()
}

fn affiliation_name(affiliation: &Affiliation) -> &'static str {
    match affiliation {
        Affiliation::Owner => "owner",
        Affiliation::Admin => "admin",
        Affiliation::Member => "member",
        Affiliation::Outcast => "outcast",
        Affiliation::None => "none",
    }
}

/// A room's subject, if `message` sets it: the room, who set it (a nick; none when the
/// room tells it on entering), and the subject (empty: none).
pub fn subject_of(message: &xmpp_parsers::message::Message) -> Option<(BareJid, Option<String>, String)> {
    if message.type_ != xmpp_parsers::message::MessageType::Groupchat || !message.bodies.is_empty() {
        return None;
    }
    let subject = message.subjects.values().next()?.clone();
    let from = message.from.as_ref()?;
    let nick = from.resource().map(|r| r.to_string());
    Some((from.to_bare(), nick, subject))
}

/// Whether a room says its configuration changed (status 104): its name may be new.
pub fn config_changed(message: &xmpp_parsers::message::Message) -> Option<BareJid> {
    // 104, as the room says it; read leniently, as occupants are.
    let changed = message.payloads.iter().any(|p| {
        p.is("x", ns::MUC_USER)
            && p.children()
                .filter(|c| c.is("status", ns::MUC_USER))
                .any(|c| c.attr(xml_ncname!("code")) == Some("104"))
    });
    changed
        .then(|| message.from.as_ref().map(|f| f.to_bare()))
        .flatten()
}

/// An invitation to a room, either kind: through the room (XEP-0045, the room sends it
/// on someone's behalf) or direct (XEP-0249, as Conversations and Gajim send). The room,
/// and who invites, if said.
pub fn invitation_of(message: &xmpp_parsers::message::Message) -> Option<(BareJid, Option<BareJid>)> {
    for payload in &message.payloads {
        if payload.is("x", "jabber:x:conference") {
            let room = payload.attr(xml_ncname!("jid"))?.parse().ok()?;
            return Some((room, message.from.as_ref().map(|f| f.to_bare())));
        }
        if payload.is("x", ns::MUC_USER)
            && let Some(invite) = payload.get_child("invite", ns::MUC_USER)
        {
            let room = message.from.as_ref()?.to_bare();
            let from = invite
                .attr(xml_ncname!("from"))
                .and_then(|f| f.parse::<Jid>().ok())
                .map(|j| j.to_bare());
            return Some((room, from));
        }
    }
    None
}

#[cfg(test)]
mod invitation_tests {
    use super::*;

    #[test]
    fn incomplete_affiliation_lists_do_not_authorise_membership_changes() {
        let empty = Element::builder("query", MUC_ADMIN).build();
        assert!(affiliation_list(&empty).unwrap().is_empty());
        let incomplete = Element::builder("query", MUC_ADMIN)
            .append(Element::builder("item", MUC_ADMIN).build())
            .build();
        assert!(affiliation_list(&incomplete).is_err());
        assert!(affiliation_list(&Element::builder("query", MUC_OWNER).build()).is_err());
    }

    #[test]
    fn only_a_creation_status_on_our_available_presence_confirms_creation() {
        for (codes, expected) in [
            (&[110, 201][..], Some(true)),
            (&[110, 210][..], Some(false)),
            (&[201][..], None),
        ] {
            let mut x =
                Element::builder("x", ns::MUC_USER).append(Element::builder("item", ns::MUC_USER).build());
            for code in codes {
                x = x.append(
                    Element::builder("status", ns::MUC_USER)
                        .attr(xml_ncname!("code").into(), code.to_string())
                        .build(),
                );
            }
            let mut presence = Presence::available().with_from("r@muc.example/n".parse::<Jid>().unwrap());
            presence.payloads.push(x.build());
            assert_eq!(join_outcome(&presence).map(|(_, r)| r.unwrap().created), expected);
            presence.type_ = PresenceType::Unavailable;
            assert!(join_outcome(&presence).is_none());
        }
    }

    #[test]
    fn room_info_distinguishes_irc_from_xmpp_without_guessing_from_the_name() {
        use xmpp_parsers::disco::DiscoInfoResult;
        for (category, kind, irc) in [
            ("conference", "irc", Some(true)),
            ("conference", "text", Some(false)),
            ("client", "pc", None),
        ] {
            let xml = format!(
                "<query xmlns='http://jabber.org/protocol/disco#info'>\
                 <identity category='{category}' type='{kind}' name='#chat on irc.example.org'/>\
                 <feature var='http://jabber.org/protocol/disco#info'/>\
                 </query>"
            );
            let element = Element::from_reader_with_prefixes(xml.as_bytes(), None).unwrap();
            let info = RoomInfo::from(ServiceInfo::from(DiscoInfoResult::try_from(element).unwrap()));
            assert_eq!(info.irc, irc);
            assert_eq!(info.name.is_some(), irc.is_some());
        }
    }

    /// As biboumi sends them (from a log of Stefan's): the others with an address of
    /// no resource, oneself with one.
    #[test]
    fn a_gateways_occupants_are_read_though_their_address_has_no_resource() {
        let other: Presence = Element::from_reader_with_prefixes(
            &br##"<presence xmlns="jabber:client" from="#vsue%irc.386.su@irc.noooooooo.ru/mouse"><x xmlns="http://jabber.org/protocol/muc#user"><item affiliation="admin" jid="mouse%irc.386.su@irc.noooooooo.ru" role="moderator"/></x></presence>"##[..],
            None,
        )
        .unwrap()
        .try_into()
        .unwrap();
        let read = occupant(&other).expect("an occupant");
        assert_eq!(read.nick, "mouse");
        assert_eq!(
            read.real_jid,
            Some("mouse%irc.386.su@irc.noooooooo.ru".parse().unwrap())
        );
        assert_eq!(
            (read.affiliation, read.role, read.is_self, read.present),
            (Affiliation::Admin, Role::Moderator, false, true)
        );

        let own: Presence = Element::from_reader_with_prefixes(
            &br##"<presence xmlns="jabber:client" from="#vsue%irc.386.su@irc.noooooooo.ru/s[x]"><x xmlns="http://jabber.org/protocol/muc#user"><status code="100"/><status code="210"/><status code="110"/><item affiliation="none" jid="s[x]%irc.386.su@irc.noooooooo.ru/xmpp_perso@noooooooo.ru" role="participant"/></x></presence>"##[..],
            None,
        )
        .unwrap()
        .try_into()
        .unwrap();
        assert!(occupant(&own).expect("oneself").is_self);
    }

    #[test]
    fn only_unavailable_muc_presence_can_omit_the_item() {
        let from: Jid = "room@muc.example/old".parse().unwrap();
        let mut presence = Presence::unavailable().with_from(from);
        assert!(occupant(&presence).is_none(), "ordinary contact presence");
        presence
            .payloads
            .push(Element::builder("x", ns::MUC_USER).build());
        let departure = occupant(&presence).unwrap();
        assert_eq!(departure.nick, "old");
        assert!(!departure.present);
        assert!(departure.new_nick.is_none());
        presence.type_ = PresenceType::None;
        assert!(occupant(&presence).is_none(), "available still needs an item");
    }

    #[test]
    fn both_kinds_of_invitation_are_read() {
        let direct: Element =
            r#"<message xmlns="jabber:client" from="alice@example.org/gajim" to="me@example.org">
            <x xmlns="jabber:x:conference" jid="team@muc.example.org"/></message>"#
                .parse()
                .unwrap();
        let direct = xmpp_parsers::message::Message::try_from(direct).unwrap();
        assert_eq!(
            invitation_of(&direct),
            Some((
                "team@muc.example.org".parse().unwrap(),
                Some("alice@example.org".parse().unwrap())
            ))
        );
        let mediated: Element = r#"<message xmlns="jabber:client" from="team@muc.example.org" to="me@example.org">
            <x xmlns="http://jabber.org/protocol/muc#user"><invite from="alice@example.org/omtalk"/></x></message>"#
            .parse()
            .unwrap();
        let mediated = xmpp_parsers::message::Message::try_from(mediated).unwrap();
        assert_eq!(
            invitation_of(&mediated),
            Some((
                "team@muc.example.org".parse().unwrap(),
                Some("alice@example.org".parse().unwrap())
            ))
        );
        assert_eq!(invitation_of(&xmpp_parsers::message::Message::chat(None)), None);
    }
}
