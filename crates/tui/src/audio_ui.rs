//! Audio controls and a recording draft bound to the chat where recording began.
use crate::{
    app::{Action, App, ChatKind, MediaState},
    audio,
};
use crossterm::event::{KeyCode, KeyEvent};
use omtalk_xmpp::BareJid;
use std::path::PathBuf;

pub struct Recorder {
    pub account: BareJid,
    pub chat: BareJid,
    opening: u64,
    pub path: PathBuf,
    pub seconds: f64,
    pub level: u8,
    pub recording: bool,
    pub busy: bool,
    pub ready: bool,
    pub error: Option<String>,
    pub button: usize,
}
impl App {
    pub fn audio_command(&mut self, seconds: Option<f64>) -> Vec<Action> {
        let Some(chat) = self.current() else {
            return Vec::new();
        };
        let under = self.selection.and_then(|(a, _)| {
            self.areas
                .message_lines
                .iter()
                .find(|(r, _)| r.y == a.1)
                .map(|(_, line)| *line)
        });
        let slot = if let Some(i) = under {
            chat.lines.get(i).and_then(|l| l.media.as_ref())
        } else {
            chat.lines
                .iter()
                .rev()
                .filter_map(|l| l.media.as_ref())
                .find(|m| matches!(&m.state, MediaState::Ready(path) if audio::supported(path)))
        };
        if let Some(slot) = slot
            && let MediaState::Ready(path) = &slot.state
            && audio::supported(path)
        {
            return vec![Action::Audio(match seconds {
                Some(s) => audio::Command::Seek(
                    path.clone(),
                    self.audio_info
                        .get(path)
                        .and_then(|i| i.as_ref().ok())
                        .map_or(s, |i| s.min(i.seconds)),
                ),
                None => audio::Command::Toggle(path.clone()),
            })];
        }
        self.status = if slot.is_some_and(|s| audio::supported(std::path::Path::new(&s.name))) {
            tr!(
                "download the selected audio first",
                "сначала скачайте выбранное аудио"
            )
        } else {
            tr!(
                "no downloaded audio selected",
                "нет загруженного аудио для проигрывания"
            )
        }
        .into();
        Vec::new()
    }
    pub fn record_voice(&mut self) -> Vec<Action> {
        if self.recorder.is_some() {
            return Vec::new();
        }
        let Some(chat) = self.current().filter(|c| c.kind != ChatKind::Server) else {
            self.status = tr!(
                "open a chat to record a voice message",
                "открой чат для записи голосового"
            )
            .into();
            return Vec::new();
        };
        let path = crate::config::cache_dir().join(format!("voice-{}.ogg", omtalk_xmpp::receipts::new_id()));
        self.recorder = Some(Recorder {
            account: chat.account.clone(),
            chat: chat.jid.clone(),
            opening: chat.opening,
            path: path.clone(),
            seconds: 0.0,
            level: 0,
            recording: true,
            busy: false,
            ready: false,
            error: None,
            button: 0,
        });
        vec![Action::Audio(audio::Command::Record(path))]
    }
    pub fn recorder_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let r = self.recorder.as_mut().unwrap();
        match key.code {
            KeyCode::Esc => self.recorder_button(2),
            KeyCode::Left | KeyCode::BackTab => {
                r.button = (r.button + 2) % 3;
                Vec::new()
            }
            KeyCode::Right | KeyCode::Tab => {
                r.button = (r.button + 1) % 3;
                Vec::new()
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                let button = r.button;
                self.recorder_button(button)
            }
            _ => Vec::new(),
        }
    }
    pub fn recorder_button(&mut self, button: usize) -> Vec<Action> {
        let Some(r) = self.recorder.as_mut() else {
            return Vec::new();
        };
        if button == 2 {
            let r = self.recorder.take().unwrap();
            return vec![Action::Audio(audio::Command::Cancel(r.path))];
        }
        if r.busy {
            return Vec::new();
        }
        if button == 0 {
            if r.recording {
                r.busy = true;
                return vec![Action::Audio(audio::Command::Finish)];
            }
            if r.ready {
                return vec![Action::Audio(audio::Command::Toggle(r.path.clone()))];
            }
        }
        if button == 1 && r.ready {
            let r = self.recorder.take().unwrap();
            let mut actions = vec![Action::Audio(audio::Command::Stop)];
            if let Some(index) = self
                .chats
                .iter()
                .position(|c| c.opening == r.opening && c.account == r.account && c.jid == r.chat)
            {
                actions.extend(self.upload(index, r.path));
            } else {
                // A room may disappear while its recording window is open.
                // Never recreate it as a direct conversation to send the draft.
                self.status = tr!(
                    "the chat closed. Recording not sent. Save a local copy instead.",
                    "чат закрылся, запись не отправлена. Можно сохранить её на диск"
                )
                .into();
                actions.extend(self.save_file(r.path));
            }
            return actions;
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audio_commands_use_ready_files_unless_the_user_selected_a_specific_row() {
        let me: BareJid = "me@example.org".parse().unwrap();
        let mut app = App::new(vec![me.clone()], crate::config::Modifier::Ctrl, 26, 30);
        let chat = app.chat(&me, &"you@example.org".parse().unwrap(), ChatKind::Direct);
        app.select(chat);
        for name in ["ready.ogg", "later.ogg"] {
            let mut line = crate::app::Line::message_sharing(
                100,
                "bob".into(),
                format!("https://example.org/{name}"),
                false,
                false,
                true,
            );
            line.media.as_mut().unwrap().state = MediaState::Ready(name.into());
            app.push(chat, line);
        }
        for state in [
            MediaState::Offered,
            MediaState::Downloading(50),
            MediaState::Failed("offline".into()),
        ] {
            app.chats[chat].lines[1].media.as_mut().unwrap().state = state;
            assert_eq!(
                app.audio_command(None),
                [Action::Audio(audio::Command::Toggle("ready.ogg".into()))]
            );
            assert_eq!(
                app.audio_command(Some(1.0)),
                [Action::Audio(audio::Command::Seek("ready.ogg".into(), 1.0))]
            );
        }
        app.areas
            .message_lines
            .push((ratatui::layout::Rect::new(0, 3, 10, 1), 1));
        app.selection = Some(((0, 3), (2, 3)));
        assert!(app.audio_command(None).is_empty());
        assert!(app.status.contains(tr!("download", "скачайте")));
        assert!(app.audio_command(Some(1.0)).is_empty());
    }
    #[test]
    fn a_closed_room_never_turns_a_pending_recording_into_a_private_message() {
        let me: BareJid = "me@example.org".parse().unwrap();
        let room: BareJid = "room@muc.example.org".parse().unwrap();
        let mut app = App::new(vec![me.clone()], crate::config::Modifier::Ctrl, 26, 30);
        let index = app.chat(&me, &room, ChatKind::Room { nick: "me".into() });
        app.select(index);
        app.record_voice();
        let draft = app.recorder.as_mut().unwrap();
        draft.recording = false;
        draft.ready = true;
        let path = draft.path.clone();
        app.remove_chat(index);
        app.chat(&me, &room, ChatKind::Direct);
        assert_eq!(app.recorder_button(1), [Action::Audio(audio::Command::Stop)]);
        assert_eq!(app.file_save.unwrap().source, path);
        assert!(app.chats[0].lines.is_empty());
    }

    #[test]
    fn recording_stays_bound_to_its_original_room_and_cancel_never_sends() {
        let me: BareJid = "me@example.org".parse().unwrap();
        let room: BareJid = "room@muc.example.org".parse().unwrap();
        let mut app = App::new(vec![me.clone()], crate::config::Modifier::Ctrl, 26, 30);
        let index = app.chat(&me, &room, ChatKind::Room { nick: "me".into() });
        app.select(index);
        assert!(matches!(
            app.record_voice().as_slice(),
            [Action::Audio(audio::Command::Record(_))]
        ));
        let target = app.recorder.as_mut().unwrap();
        target.recording = false;
        target.ready = true;
        let private = app.chat(&me, &"other@example.org".parse().unwrap(), ChatKind::Direct);
        app.select(private);
        let actions = app.recorder_button(1);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a,Action::Upload{account,to,room:true,..}if account==&me&&to==&room))
        );
        app.record_voice();
        let actions = app.recorder_button(2);
        assert!(matches!(
            actions.as_slice(),
            [Action::Audio(audio::Command::Cancel(_))]
        ));
        assert!(app.recorder.is_none());
    }
}
