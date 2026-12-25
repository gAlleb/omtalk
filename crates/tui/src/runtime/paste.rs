//! A clipboard read may finish after a switch of chat, window or input field.
use super::{App, BareJid, ChatKind, Jid, Msg, Shared, clipboard};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct PasteTarget {
    epoch: u64,
    field: PasteField,
    pub(super) allow_picture: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum PasteField {
    File(String),
    Setting(usize),
    Form(BareJid, Jid, Option<usize>),
    Emoji,
    Chat(Option<(BareJid, BareJid)>),
}

impl PasteTarget {
    pub(super) fn capture(app: &App) -> Self {
        let field = if let Some(save) = &app.file_save {
            PasteField::File(save.id.clone())
        } else if let Some(settings) = &app.settings {
            PasteField::Setting(settings.cursor)
        } else if let Some(service) = &app.services {
            PasteField::Form(
                service.account.clone(),
                service.jid.clone(),
                service.form.as_ref().map(|f| f.focus),
            )
        } else if app.emoji.is_some() {
            PasteField::Emoji
        } else {
            PasteField::Chat(app.current().map(|c| (c.account.clone(), c.jid.clone())))
        };
        let allow_picture = matches!(field, PasteField::Chat(Some(_)))
            && app.input.is_empty()
            && app.editing.is_none()
            && app.replying.is_none()
            && app.recorder.is_none()
            && app.keys.is_none()
            && app.search.is_none()
            && app.current().is_some_and(|c| c.kind != ChatKind::Server);
        Self {
            epoch: app.input_epoch,
            field,
            allow_picture,
        }
    }
}

pub(super) async fn read_clipboard(primary: bool, target: PasteTarget, shared: Shared) {
    let tell = |msg| drop(shared.tx.send(msg));
    let folder = shared.cache.join("pasted");
    let pasted = tokio::task::spawn_blocking(move || {
        // A picture in the clipboard is kept as a file and offered for sending.
        if !primary && target.allow_picture && clipboard::holds_image() {
            return clipboard::image_to(&folder).map(Err);
        }
        if primary {
            clipboard::primary()
        } else {
            clipboard::clipboard()
        }
        .map(Ok)
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match pasted {
        Ok(Ok(text)) => tell(Msg::Paste(target, text)),
        Ok(Err(picture)) => tell(Msg::Offer(target, picture)),
        Err(e) => tell(Msg::Status(e)),
    }
}
