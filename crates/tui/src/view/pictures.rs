//! A bounded working set of decoded attachments. Keep row heights stable when
//! a preview leaves memory, and request it again when it scrolls into view.

use super::{App, MediaState, PathBuf, StatefulProtocol};
use std::collections::{HashMap, HashSet, VecDeque};

const RESIDENT: usize = 32;
const DECODERS: usize = 2;

#[derive(Default)]
pub struct Pictures {
    images: HashMap<String, StatefulProtocol>,
    recent: VecDeque<String>,
    known: HashSet<String>,
    pending: HashSet<String>,
    failed: HashSet<String>,
}

impl Pictures {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, url: String, protocol: StatefulProtocol) {
        if !url.starts_with("avatar:") {
            self.pending.remove(&url);
            self.known.insert(url.clone());
            self.touch(&url);
            if self.recent.len() > RESIDENT
                && let Some(old) = self.recent.pop_front()
            {
                self.images.remove(&old);
            }
        }
        self.images.insert(url, protocol);
    }

    pub fn failed(&mut self, url: String) {
        self.pending.remove(&url);
        self.known.remove(&url);
        self.failed.insert(url);
    }

    fn touch(&mut self, url: &str) {
        self.recent.retain(|s| s != url);
        self.recent.push_back(url.to_owned());
    }

    pub(super) fn contains_key(&self, url: &str) -> bool {
        self.known.contains(url)
    }

    pub(super) fn get_mut(&mut self, url: &str) -> Option<&mut StatefulProtocol> {
        self.images.get_mut(url)
    }

    /// Ask only for what the last frame actually showed, newest first. Even
    /// rapid scrolling never queues up work for hundreds of off-screen photos.
    pub fn requests(&mut self, app: &App) -> Vec<(String, PathBuf)> {
        let mut requests = Vec::new();
        let Some(chat) = app.current() else {
            return requests;
        };
        let mut visible = HashSet::new();
        for (_, i) in app.areas.message_lines.iter().rev() {
            let Some(slot) = chat
                .lines
                .get(*i)
                .and_then(|l| l.media.as_ref())
                .filter(|s| s.image)
            else {
                continue;
            };
            let MediaState::Ready(path) = &slot.state else {
                continue;
            };
            let url = &slot.url;
            if self.failed.contains(url) || !visible.insert(url) {
                continue;
            }
            if visible.len() > RESIDENT {
                break;
            }
            if self.images.contains_key(url) {
                self.touch(url);
            } else if self.pending.len() < DECODERS && self.pending.insert(url.clone()) {
                requests.push((url.clone(), path.clone()));
            }
        }
        requests
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{ChatKind, Line};
    use crate::config::Modifier;
    use ratatui::layout::Rect;

    #[test]
    fn only_visible_pictures_are_requested_and_eviction_keeps_their_height() {
        let me: omtalk_xmpp::BareJid = "me@example.org".parse().unwrap();
        let mut app = App::new(vec![me.clone()], Modifier::Ctrl, 26, 30);
        let chat = app.chat(&me, &"you@example.org".parse().unwrap(), ChatKind::Direct);
        app.select(chat);
        let mut pictures = Pictures::new();
        let url = |i| format!("https://example.org/{i}.png");
        for i in 0..=RESIDENT {
            let mut line = Line::message_sharing(100, "alice".into(), url(i), false, false, true);
            line.media.as_mut().unwrap().state = MediaState::Ready(format!("{i}.png").into());
            app.push(chat, line);
        }
        assert!(pictures.requests(&app).is_empty());
        app.areas.message_lines = (0..5).map(|i| (Rect::default(), i)).collect();
        let first = pictures.requests(&app);
        assert_eq!(first.len(), DECODERS);
        assert_eq!(first[0].0, url(4));
        assert!(pictures.requests(&app).is_empty(), "decoders already occupied");
        for (link, _) in first {
            pictures.failed(link);
        }
        assert_eq!(pictures.requests(&app)[0].0, url(2), "do not retry bad images");

        let picker = ratatui_image::picker::Picker::halfblocks();
        let mut pictures = Pictures::new();
        for i in 0..=RESIDENT {
            app.areas.message_lines = vec![(Rect::default(), i)];
            assert_eq!(pictures.requests(&app)[0].0, url(i));
            pictures.insert(
                url(i),
                picker.new_resize_protocol(image::DynamicImage::new_rgb8(4, 4)),
            );
        }
        assert_eq!(pictures.images.len(), RESIDENT);
        assert!(pictures.contains_key(&url(0)), "still occupies the same rows");
        assert!(pictures.get_mut(&url(0)).is_none());
        app.areas.message_lines = vec![(Rect::default(), 0)];
        assert_eq!(pictures.requests(&app)[0].0, url(0));
    }
}
