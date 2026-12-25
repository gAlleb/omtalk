//! The account's room bookmarks (XEP-0402), shared by its clients: Gajim, Conversations,
//! Monal and Dino keep the rooms one is in, and the nick used there, here. Entering a
//! room under the same nick as the other clients makes one occupant with several
//! connections; a different nick makes two.

use xmpp_parsers::bookmarks2::Conference;
use xmpp_parsers::jid::BareJid;
use xmpp_parsers::minidom::Element;
use xmpp_parsers::minidom::rxml::{Namespace, xml_ncname};

use crate::pep::Access;
use crate::{Account, Error};

pub const NODE: &str = "urn:xmpp:bookmarks:1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub room: BareJid,
    pub name: Option<String>,
    pub nick: Option<String>,
    pub autojoin: bool,
}

pub enum Change<'a> {
    Nick(&'a str),
    DisableAutojoin,
}

/// Keep the original XML, including foreign extensions, passwords and attributes
/// that a particular version of xmpp-parsers may not recognise.
fn changed(xml: Option<Element>, change: Change<'_>) -> Result<Option<Element>, Error> {
    let mut xml = match xml {
        Some(xml) if xml.is("conference", NODE) => xml,
        Some(_) => return Err(Error::Unexpected("invalid room bookmark".into())),
        None if matches!(change, Change::DisableAutojoin) => return Ok(None),
        None => Element::builder("conference", NODE)
            .attr(xml_ncname!("autojoin").into(), "true")
            .build(),
    };
    match change {
        Change::Nick(nick) => {
            let new = Element::builder("nick", NODE).append(nick).build();
            if let Some(previous) = xml.get_child_mut("nick", NODE) {
                *previous = new;
            } else {
                xml.append_child(new);
            }
        }
        Change::DisableAutojoin => {
            if !matches!(xml.attr(xml_ncname!("autojoin")), Some("1" | "true")) {
                return Ok(None);
            }
            xml.set_attr(Namespace::NONE, xml_ncname!("autojoin").into(), "false");
        }
    }
    Ok(Some(xml))
}

impl Account {
    async fn bookmark_items(&self) -> Result<Vec<crate::PepItem>, Error> {
        match self.items(self.jid(), NODE).await {
            Err(Error::Stanza(e))
                if e.defined_condition == xmpp_parsers::stanza_error::DefinedCondition::ItemNotFound =>
            {
                Ok(Vec::new())
            }
            result => result,
        }
    }

    /// Edit just one field. Never publish if reading the original failed.
    pub async fn update_bookmark(&self, room: &BareJid, change: Change<'_>) -> Result<(), Error> {
        let _guard = self.bookmark_updates.lock().await;
        let item = self.bookmark_items().await?.into_iter().find(|item| {
            item.id
                .as_deref()
                .and_then(|id| id.parse::<BareJid>().ok())
                .as_ref()
                == Some(room)
        });
        let (id, xml) = match item {
            Some(item) => (item.id, Some(item.payload)),
            None => (None, None),
        };
        if let Some(xml) = changed(xml, change)? {
            self.publish(
                NODE,
                Some(id.as_deref().unwrap_or(room.as_str())),
                xml,
                Access::Owner,
            )
            .await?;
        }
        Ok(())
    }

    /// The bookmarks, or none if the account has never had any.
    pub async fn bookmarks(&self) -> Result<Vec<Bookmark>, Error> {
        let items = self.bookmark_items().await?;
        Ok(items
            .into_iter()
            .filter_map(|item| {
                let room = item.id?.parse().ok()?;
                // An unreadable conference is still an existing bookmark. Treat it
                // as disabled and do not replace it with a new one on manual join.
                let conference = Conference::try_from(item.payload).unwrap_or_default();
                Some(Bookmark {
                    room,
                    name: conference.name,
                    nick: conference.nick.map(|n| n.to_string()),
                    autojoin: conference.autojoin,
                })
            })
            .collect())
    }

    /// Adds or replaces the bookmark for `bookmark.room`, visible to this account only.
    pub async fn bookmark(&self, bookmark: &Bookmark) -> Result<(), Error> {
        let _guard = self.bookmark_updates.lock().await;
        let mut conference = Element::builder("conference", NODE);
        if bookmark.autojoin {
            conference = conference.attr(xml_ncname!("autojoin").into(), "true");
        }
        if let Some(name) = &bookmark.name {
            conference = conference.attr(xml_ncname!("name").into(), name.as_str());
        }
        if let Some(nick) = &bookmark.nick {
            conference = conference.append(Element::builder("nick", NODE).append(nick.as_str()).build());
        }
        self.publish(
            NODE,
            Some(bookmark.room.as_str()),
            conference.build(),
            Access::Owner,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_one_bookmark_field_preserves_another_clients_data() {
        let raw: Element = format!(
            "<conference xmlns='{NODE}' name='Lab' autojoin='1' custom='yes'>
            <nick>First</nick><password>example</password>
            <extensions><a xmlns='urn:test'>keep</a></extensions></conference>"
        )
        .parse()
        .unwrap();
        let updated = changed(Some(raw.clone()), Change::Nick("Second"))
            .unwrap()
            .unwrap();
        assert_eq!(updated.get_child("nick", NODE).unwrap().text(), "Second");
        assert_eq!(updated.attr(xml_ncname!("autojoin")), Some("1"));
        let disabled = changed(Some(updated), Change::DisableAutojoin).unwrap().unwrap();
        assert_eq!(disabled.get_child("nick", NODE).unwrap().text(), "Second");
        assert_eq!(disabled.attr(xml_ncname!("autojoin")), Some("false"));
        for field in ["password", "extensions"] {
            assert_eq!(disabled.get_child(field, NODE), raw.get_child(field, NODE));
        }
        assert_eq!(disabled.attr(xml_ncname!("custom")), Some("yes"));
        assert_eq!(disabled.attr(xml_ncname!("name")), Some("Lab"));
        assert!(
            changed(Some(disabled), Change::DisableAutojoin)
                .unwrap()
                .is_none()
        );
        assert!(changed(None, Change::DisableAutojoin).unwrap().is_none());
        let invalid = Element::builder("unrelated", NODE).build();
        assert!(changed(Some(invalid), Change::Nick("Second")).is_err());
    }
}
