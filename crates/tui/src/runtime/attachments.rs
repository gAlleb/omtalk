//! File transfer, cache lookup and background preview work.
use super::*;

/// Reject an upload that either the service or another omtalk cannot accept.
fn upload_size(plain: u64, encrypted: bool, server: Option<u64>) -> Result<u64, String> {
    let size = plain.saturating_add(if encrypted { omtalk_media::TAG_SIZE } else { 0 });
    if let Some(max) = server
        && size > max
    {
        return Err(trf!(
            "the server accepts at most {max} bytes, including encryption overhead",
            "сервер принимает максимум {max} байт с учётом шифрования"
        ));
    }
    if size > omtalk_media::MAX_SIZE {
        return Err(trf!(
            "other omtalk clients cannot download more than {} MiB, including encryption overhead",
            "другой omtalk не скачает файл больше {} МиБ с учётом шифрования",
            omtalk_media::MAX_SIZE / (1024 * 1024)
        ));
    }
    Ok(size)
}

async fn upload_snapshot(
    path: &std::path::Path,
    encrypted: bool,
    server: Option<u64>,
) -> Result<Arc<[u8]>, String> {
    use tokio::io::AsyncReadExt;
    let error = |e| format!("{}: {e}", path.display());
    let file = tokio::fs::File::open(path).await.map_err(error)?;
    let len = file.metadata().await.map_err(error)?.len();
    upload_size(len, encrypted, server)?;
    let mut data = Vec::with_capacity(len as usize + 1);
    // A growing file must not invalidate the check or consume unbounded memory.
    file.take(len + 1).read_to_end(&mut data).await.map_err(error)?;
    if data.len() as u64 != len {
        return Err(tr!("the file changed while reading", "файл изменился во время чтения").into());
    }
    Ok(data.into())
}

/// Puts the file up on the account's upload service, sealed if `encrypted`, and gives
/// the link to share. The progress goes to the file's line as it moves.
pub(super) async fn upload(
    xmpp: &Account,
    shared: &Shared,
    account: &BareJid,
    path: &std::path::Path,
    encrypted: bool,
    id: &str,
) -> Result<(String, Arc<[u8]>), String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let service = xmpp
        .upload_service()
        .await
        .map_err(|e| e.to_string())?
        .ok_or(tr!("the server takes no files", "сервер не принимает файлы"))?;
    let data = upload_snapshot(path, encrypted, service.max_size).await?;
    let (body, secret) = if encrypted {
        let sealed = omtalk_media::encrypt(&data);
        (sealed.data.into(), Some((sealed.iv, sealed.key)))
    } else {
        (data.clone(), None)
    };
    let content_type = content_type(&name);
    let slot = xmpp
        .upload_slot(&service.jid, &name, body.len() as u64, content_type)
        .await
        .map_err(|e| service_error(&e))?;
    let (tx, account, id) = (shared.tx.clone(), account.clone(), id.to_owned());
    let last = std::sync::atomic::AtomicU8::new(0);
    omtalk_media::upload(
        &slot.put,
        &slot.headers,
        body,
        content_type,
        move |sent, total| {
            let percent = (sent * 100 / total.max(1)) as u8;
            // Only when the number changes: a hundred redraws at most.
            if last.swap(percent, std::sync::atomic::Ordering::Relaxed) != percent {
                let _ = tx.send(Msg::Delivery {
                    account: account.clone(),
                    id: id.clone(),
                    state: Delivery::Uploading(percent),
                });
            }
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    let link = match secret {
        Some((iv, key)) => omtalk_media::aesgcm_link(&slot.get, &iv, &key),
        None => slot.get,
    };
    Ok((link, data))
}

/// The type to name a file by, from its extension, for the few that matter.
fn content_type(name: &str) -> Option<&'static str> {
    let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "mp4" => "video/mp4",
        "ogg" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "wav" | "wave" => "audio/wav",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "m4a" => "audio/mp4",
        _ => return None,
    })
}

pub(super) fn attachment_delivery(sent: Result<(), omtalk_omemo::Error>) -> Result<Delivery, String> {
    match sent {
        Ok(()) => Ok(Delivery::Sent),
        Err(omtalk_omemo::Error::Xmpp(omtalk_xmpp::Error::Queued)) => Ok(Delivery::Queued),
        Err(e) => Err(omemo_error(&e)),
    }
}

/// History and preference changes use the same recognition/download policy as live messages.
pub(super) fn analyse_audio(app: &mut App, path: &std::path::Path, shared: &Shared) {
    if !crate::audio::supported(path)
        || app.audio_info.contains_key(path)
        || !app.audio_pending.insert(path.to_owned())
    {
        return;
    }
    let path = path.to_owned();
    let tx = shared.tx.clone();
    tokio::spawn(async move {
        static SCANS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let Ok(_permit) = SCANS.acquire().await else {
            return;
        };
        let scan = path.clone();
        let info = tokio::task::spawn_blocking(move || crate::audio::inspect(&scan))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        let _ = tx.send(Msg::AudioInfo(path, info));
    });
}

/// The viewer and Save use the original on disk. A terminal preview is at
/// most 48 by 10 cells, so retaining the full resolution only wastes memory.
pub(super) fn thumbnail(path: &std::path::Path) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(192 * 1024 * 1024);
    reader.limits(limits);
    let full = reader.decode().ok()?;
    Some(if full.width() > 768 || full.height() > 384 {
        full.thumbnail(768, 384)
    } else {
        full
    })
}

pub(super) fn prepare_media(lines: &mut [Line], shared: &Shared) {
    let mut links = std::collections::HashSet::new();
    for line in lines.iter_mut().rev() {
        line.set_image_links(shared.image_links);
        if let Some(media) = &line.media
            && links.insert(&media.link)
        {
            fetch_if_media(&media.link, true, shared);
        }
    }
}

pub(super) fn fetch_if_media(text: &str, shared_file: bool, shared: &Shared) {
    let media = if shared_file {
        omtalk_media::Media::shared(text)
    } else {
        omtalk_media::Media::from_text(text).or_else(|| {
            shared
                .image_links
                .then(|| omtalk_media::Media::image_link(text))
                .flatten()
        })
    };
    let Some(media) = media else {
        return;
    };
    // Not by itself: what is here already shows, the rest waits for a click.
    if !shared.auto_download && media.cached(&shared.cache).is_none() {
        let _ = shared.tx.send(Msg::Media {
            url: media.url().to_owned(),
            state: MediaState::Offered,
        });
        return;
    }
    tokio::spawn(fetch_media(text.trim().to_owned(), shared.clone()));
}

/// Fetches (and decrypts) a shared file into the cache, and tells the interface.
pub(super) async fn fetch_media(link: String, shared: Shared) {
    let Some(media) = omtalk_media::Media::shared(&link) else {
        return;
    };
    static ACTIVE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::LazyLock::new(Default::default);
    struct Flight(PathBuf);
    impl Drop for Flight {
        fn drop(&mut self) {
            ACTIVE.lock().unwrap().remove(&self.0);
        }
    }
    let key = media.cache_path(&shared.cache);
    if !ACTIVE.lock().unwrap().insert(key.clone()) {
        return;
    }
    let _flight = Flight(key);
    let (tx, url) = (shared.tx.clone(), media.url().to_owned());
    let last = std::sync::atomic::AtomicU8::new(0);
    let progress = move |got: u64, total: Option<u64>| {
        let Some(total) = total.filter(|t| *t > 0) else {
            return;
        };
        let percent = (got * 100 / total).min(99) as u8;
        // Only when the number changes: a hundred redraws at most.
        if last.swap(percent, std::sync::atomic::Ordering::Relaxed) != percent {
            let _ = tx.send(Msg::Media {
                url: url.clone(),
                state: MediaState::Downloading(percent),
            });
        }
    };
    if let Some(path) = media.cached(&shared.cache) {
        let _ = shared.tx.send(Msg::Media {
            url: media.url().to_owned(),
            state: MediaState::Ready(path),
        });
        return;
    }
    let _ = shared.tx.send(Msg::Media {
        url: media.url().to_owned(),
        state: MediaState::Loading,
    });
    // A catch-up across many chats can contain dozens of large attachments.
    // Disk hits above do not have to wait for the network.
    static DOWNLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
    let Ok(_permit) = DOWNLOADS.acquire().await else {
        return;
    };
    let retrying = |attempt| {
        let _ = shared.tx.send(Msg::Media {
            url: media.url().to_owned(),
            state: MediaState::Retrying(attempt),
        });
    };
    let state = match media.fetch_with_retry(&shared.cache, progress, retrying).await {
        Ok(path) => MediaState::Ready(path),
        Err(error) => MediaState::Failed(error.to_string()),
    };
    let _ = shared.tx.send(Msg::Media {
        url: media.url().to_owned(),
        state,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use omtalk_media::{MAX_SIZE, Media, TAG_SIZE};

    #[test]
    fn upload_size_counts_the_wire_body_for_both_limits() {
        let tag = omtalk_media::encrypt(&[]).data.len() as u64;
        assert_eq!(tag, TAG_SIZE);
        for (encrypted, overhead) in [(true, tag), (false, 0)] {
            for server in [None, Some(MAX_SIZE + 10), Some(10_000)] {
                let max = server.unwrap_or(MAX_SIZE).min(MAX_SIZE);
                assert_eq!(upload_size(max - overhead, encrypted, server), Ok(max));
                assert_eq!(upload_size(max - overhead - 1, encrypted, server), Ok(max - 1));
                assert!(upload_size(max - overhead + 1, encrypted, server).is_err());
                assert!(upload_size(u64::MAX, encrypted, server).is_err());
            }
        }
    }

    #[tokio::test]
    async fn cache_publishes_the_uploaded_snapshot_even_if_the_source_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        std::fs::write(&path, b"sent pixels").unwrap();
        let snapshot = upload_snapshot(&path, false, Some(11)).await.unwrap();
        std::fs::write(&path, b"new picture").unwrap();
        let media = Media::shared("https://example.org/photo.png").unwrap();
        let cache = dir.path().join("cache");
        let result = media.cache_bytes(&cache, &snapshot).await.unwrap();
        assert_eq!(std::fs::read(result).unwrap(), b"sent pixels");
        // A rename failure must leave neither a partial cached file nor a .part.
        let bad = dir.path().join("bad");
        let target = media.cache_path(&bad);
        std::fs::create_dir_all(&target).unwrap();
        assert!(media.cache_bytes(&bad, &snapshot).await.is_err());
        assert!(media.cached(&bad).is_none());
        assert_eq!(std::fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn queue_is_not_a_failed_upload_and_a_later_receipt_counts() {
        let me: BareJid = "me@example.org".parse().unwrap();
        let peer = "you@example.org".parse().unwrap();
        let mut app = App::new(vec![me.clone()], crate::config::Modifier::Ctrl, 26, 30);
        let chat = app.chat(&me, &peer, ChatKind::Direct);
        app.upload(chat, "file.txt".into());
        let id = app.chats[chat].lines[0].id.clone().unwrap();
        app.uploaded(&me, &id, "https://example.org/file.txt");
        let state = attachment_delivery(Err(omtalk_xmpp::Error::Queued.into())).unwrap();
        assert_eq!(state, Delivery::Queued);
        app.delivery(&me, &id, state);
        app.delivery_from(&me, &peer, &id, Delivery::Delivered);
        assert_eq!(app.chats[chat].lines.len(), 1);
        assert_eq!(app.chats[chat].lines[0].delivery, Some(Delivery::Delivered));
        assert_eq!(attachment_delivery(Ok(())), Ok(Delivery::Sent));
        assert!(attachment_delivery(Err(omtalk_xmpp::Error::Stopped.into())).is_err());
    }

    #[test]
    fn an_open_upload_remains_the_target_of_play_and_seek_as_the_cache_takes_over() {
        let dir = tempfile::tempdir().unwrap();
        let shared = crate::runtime::audit::shared(&dir);
        let me: BareJid = "me@example.org".parse().unwrap();
        let peer = "you@example.org".parse().unwrap();
        let mut app = App::new(vec![me.clone()], crate::config::Modifier::Ctrl, 26, 30);
        let chat = app.chat(&me, &peer, ChatKind::Direct);
        app.select(chat);
        let source = dir.path().join("recording.ogg");
        let path = dir.path().join("cached.ogg");
        app.upload(chat, dir.path().join("earlier.ogg"));
        app.upload(chat, source.clone());
        let id = app.chats[chat].lines[1].id.clone().unwrap();
        app.playback = crate::audio::Playback {
            path: source.clone(),
            seconds: 2.5,
            playing: true,
            stopped: false,
        };
        app.audio_pending.insert(path.clone()); // no real decoder in this UI test
        let link = "https://example.org/recording.ogg".to_owned();
        apply(
            &mut app,
            Msg::Uploaded {
                account: me,
                id,
                source,
                link: link.clone(),
                cached: Some((link, path.clone())),
            },
            &shared,
        );
        assert_eq!(app.playback.path, path);
        assert!(app.playback.playing);
        assert_eq!(app.playback.seconds, 2.5);
        assert_eq!(
            app.audio_command(None),
            [Action::Audio(crate::audio::Command::Toggle(path.clone()))]
        );
        assert_eq!(
            app.audio_command(Some(1.0)),
            [Action::Audio(crate::audio::Command::Seek(path, 1.0))]
        );
    }

    #[test]
    fn partial_delivery_notices_identify_the_affected_chat() {
        let me: BareJid = "me@example.org".parse().unwrap();
        let room: BareJid = "room@muc.example.org".parse().unwrap();
        let other: BareJid = "other@example.org".parse().unwrap();
        let report = omtalk_omemo::SendReport {
            failed: vec![(other.clone(), 42, omtalk_xmpp::Error::Timeout.into())],
            untrusted: vec![(other.clone(), 43)],
            without_omemo: vec![other.clone()],
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        report_omemo(|msg| tx.send(msg).unwrap(), &me, &room, report);
        for expected in ["42", "43", "OMEMO"] {
            let Msg::Notice { account, chat, text } = rx.try_recv().unwrap() else {
                panic!("missing notice")
            };
            assert_eq!(account, me);
            assert_eq!(chat.as_ref(), Some(&room));
            assert!(text.contains(other.as_str()) && text.contains(expected), "{text}");
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn thumbnail_limits_pixels_and_leaves_the_original_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        image::DynamicImage::new_rgb8(1536, 480).save(&path).unwrap();
        let preview = thumbnail(&path).unwrap();
        assert_eq!((preview.width(), preview.height()), (768, 240));
        assert_eq!(image::image_dimensions(&path).unwrap(), (1536, 480));
        std::fs::write(&path, b"broken image").unwrap();
        assert!(thumbnail(&path).is_none());
    }

    /// Run alone with --ignored --nocapture. This measures the first frame from
    /// already restored messages, then a cache hit on disk, without a network or
    /// database. Process-wide high water marks are meaningful only in isolation.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "manual time and peak memory measurement for a warm media cache"]
    fn audit_picture_startup() {
        let memory = || {
            std::fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .filter(|s| s.starts_with("VmRSS:") || s.starts_with("VmHWM:"))
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("photo.bmp");
        image::DynamicImage::new_rgb8(4000, 3000).save(&photo).unwrap();
        let me: BareJid = "me@example.org".parse().unwrap();
        let mut app = App::new(vec![me.clone()], crate::config::Modifier::Ctrl, 26, 30);
        for i in 0..30 {
            let peer = format!("user{i}@example.org").parse().unwrap();
            let chat = app.chat(&me, &peer, ChatKind::Direct);
            let url = format!("https://example.org/{i}.bmp");
            let path = dir.path().join(format!("{i}.bmp"));
            std::fs::hard_link(&photo, &path).unwrap();
            let mut line = Line::message_sharing(100, "alice".into(), url, false, false, true);
            line.media.as_mut().unwrap().state = MediaState::Ready(path);
            app.push(chat, line);
        }
        app.select(0);
        let mut pictures = Pictures::new();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        eprintln!("30 chats, one 4000x3000 photo each, before draw: {}", memory());
        let start = std::time::Instant::now();
        terminal.draw(|f| view::draw(f, &mut app, &mut pictures)).unwrap();
        eprintln!("first frame: {:?}, {}", start.elapsed(), memory());
        let requests = pictures.requests(&app);
        assert_eq!(requests.len(), 1);
        let picker = ratatui_image::picker::Picker::halfblocks();
        for (url, path) in requests {
            let preview = thumbnail(&path).unwrap();
            assert_eq!((preview.width(), preview.height()), (512, 384));
            pictures.insert(url, picker.new_resize_protocol(preview));
        }
        terminal.draw(|f| view::draw(f, &mut app, &mut pictures)).unwrap();
        assert!(pictures.requests(&app).is_empty());
        eprintln!("one thumbnail displayed: {:?}, {}", start.elapsed(), memory());
    }
}
