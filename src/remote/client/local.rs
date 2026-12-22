//! The work a remote account's commands classified Local do on this
//! computer (ADR-003): file and folder pickers, the log, the clipboard,
//! picture editing, sticker making, app updates and the account's local
//! settings. Nothing here starts the WhatsApp engine or touches the server;
//! a result that must reach WhatsApp (a made sticker to send) goes back
//! through the account's router as the Action it is.
//!
//! The pickers and helpers are the ones the local worker uses
//! (`picture_edit`, `sticker_maker`, `wallpaper`, `opener`, `updates`,
//! `media_files`), with the same dialog titles and failure words. The media
//! cache here holds the account's copies of the server's files (step 3.4):
//! Settings measures and empties it, attachments are saved from it, and a
//! copy found gone is fetched again. Local commands whose work needs the
//! replica or the local worker's archive (exports, sticker packs, chat
//! sounds, link previews, GIF search) are not handled yet: a person who asks
//! for one is told so, and background ones are dropped. A call's devices go
//! to the connection's task, which has the call's sound (the `voice` module).

use std::sync::Arc;

use tokio::sync::mpsc;

use super::Shared;
use super::media::ClientMedia;
use crate::backend::{Command, Event, Waker};
use crate::i18n::Locale;
use crate::paths::AccountDirs;
use crate::remote::classify::command_name;
use crate::util::{Words, sticker_failure, sticker_not_made, words};

/// What the router does after a Local command.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Handled {
    /// Carry on reading commands.
    Done,
    /// The window closed this account's backend.
    Shutdown,
}

/// One remote account's local side.
pub(super) struct Local {
    pub(super) dirs: AccountDirs,
    pub(super) locale: Locale,
    pub(super) events: std::sync::mpsc::Sender<Event>,
    pub(super) waker: Waker,
    /// The account's own command queue, for a result that is an Action.
    /// Weak, so the queue closes once the window's backend is gone.
    pub(super) reroute: mpsc::WeakUnboundedSender<Command>,
    pub(super) link: Arc<Shared>,
    /// The account's copies of the server's files.
    pub(super) media: ClientMedia,
}

/// The words for something a remote account cannot do yet.
pub(super) fn not_yet(locale: Locale) -> String {
    words(locale, Words::NotYetOnServer)
}

impl Local {
    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
        self.waker.wake();
    }

    /// Runs one Local command. Blocking work (dialogs, decoding, encoding,
    /// files) goes to the runtime's blocking threads, so the router keeps
    /// reading.
    pub(super) fn handle(&mut self, command: Command) -> Handled {
        let name = command_name(&command);
        match command {
            Command::Shutdown => return Handled::Shutdown,
            Command::SetLocale(locale) => {
                self.locale = locale;
                self.link.set_locale(locale);
            }
            // The process-wide proxy, which the updater reads. The link to
            // the server does not use it yet.
            Command::SetProxy(setting) => crate::proxy::configure(&setting),
            // This computer woke: a connection open across the sleep may
            // look up while nothing arrives.
            Command::Resumed => self.link.reconnect_now(),
            Command::PrepareClipboardImage(path) => {
                let (events, waker) = (self.events.clone(), self.waker.clone());
                tokio::task::spawn_blocking(move || {
                    let result = image::open(&path)
                        .map_err(|error| error.to_string())
                        .map(|img| {
                            let rgba = img.to_rgba8();
                            let (width, height) = rgba.dimensions();
                            crate::model::DecodedImage {
                                width: width as usize,
                                height: height as usize,
                                bytes: rgba.into_raw(),
                            }
                        });
                    let _ = events.send(Event::ClipboardImage(result));
                    waker.wake();
                });
            }
            Command::PreparePicturePreview {
                target,
                width,
                height,
                rgba,
            } => {
                let (events, waker) = (self.events.clone(), self.waker.clone());
                tokio::task::spawn_blocking(move || {
                    let image = crate::backend::picture_edit::preview(width, height, &rgba);
                    let _ = events.send(Event::PicturePreviewReady { target, image });
                    waker.wake();
                });
            }
            Command::InspectPicture { target, path } => {
                let (events, waker, locale) =
                    (self.events.clone(), self.waker.clone(), self.locale);
                tokio::task::spawn_blocking(move || {
                    let result = std::fs::read(&path)
                        .map_err(|error| error.to_string())
                        .and_then(|bytes| crate::backend::picture_edit::inspect(&bytes))
                        .map_err(|error| sticker_failure(locale, &error));
                    let _ = events.send(Event::PictureInspected { target, result });
                    waker.wake();
                });
            }
            Command::ApplyPictureEdit {
                target,
                source,
                width,
                height,
                crop,
                turns,
            } => {
                let (events, waker, locale) =
                    (self.events.clone(), self.waker.clone(), self.locale);
                let dir = self.dirs.media_cache_dir().join("edited");
                tokio::task::spawn_blocking(move || {
                    let result = crate::backend::picture_edit::write(
                        &source, width, height, crop, turns, &dir,
                    )
                    .map_err(|error| sticker_failure(locale, &error));
                    let _ = events.send(Event::PictureEdited { target, result });
                    waker.wake();
                });
            }
            Command::MakeSticker {
                source,
                crop,
                transparent,
                emojis,
                chat,
                quoting,
            } => self.make_sticker(source, crop, transparent, emojis, chat, quoting),
            Command::LoadStorageStats { token } => self.measure(token, false),
            Command::ClearMediaCache { token } => self.measure(token, true),
            Command::AttachmentMissing {
                chat,
                message,
                card,
                path,
            } => self.missing(chat, message, card, &path),
            // A call's devices are with its sound, on the connection's task.
            Command::SetPreferredDevices(_)
            | Command::RefreshCallDevices
            | Command::SetCallSpeakerMuted(_)
            | Command::SetCallMicrophone(_)
            | Command::SetCallSpeaker(_)
            | Command::SetCallCameraDevice(_) => {
                let _ = self.link.control.send(super::Control::Devices {
                    account: self.media.account().clone(),
                    command: Box::new(command),
                });
            }
            // No replica (Phase 5) to start over.
            Command::StartOverArchive
            | Command::SetDownloadFolder(_)
            | Command::SetChatExportAllowed(_)
            | Command::CancelChatExport
            | Command::FetchLinkPreview { .. }
            | Command::FetchGifAnimation { .. } => {
                log::debug!("remote account: {name} is not handled here yet");
            }
            #[cfg(feature = "gui")]
            command @ (Command::PickFiles { .. }
            | Command::SaveAttachmentAs { .. }
            | Command::SaveAttachments { .. }
            | Command::ShowFileInFolder { .. }
            | Command::PickStatusImage { .. }
            | Command::PickChatSound(_)
            | Command::PickNotificationSound { .. }
            | Command::PickDownloadFolder
            | Command::PickWallpaperImage
            | Command::RemoveWallpaperImage
            | Command::PickStickerPicture
            | Command::OpenLog(_)
            | Command::CheckForUpdates
            | Command::InspectUpdate
            | Command::DownloadUpdate { .. }
            | Command::InstallUpdate { .. }) => self.desktop(command),
            _ => {
                log::debug!("remote account: {name} is not available yet");
                self.emit(Event::Error(not_yet(self.locale)));
            }
        }
        Handled::Done
    }

    /// Measures the media cache for Settings, after emptying it when
    /// `clear`, as the local worker does.
    fn measure(&self, token: u64, clear: bool) {
        let (events, waker, media) = (self.events.clone(), self.waker.clone(), self.media.clone());
        let dir = self.dirs.media_cache_dir();
        let dirs = self.dirs.clone();
        tokio::task::spawn_blocking(move || {
            if clear {
                if crate::backend::media_files::clear_media(&dir).is_err() {
                    log::warn!("could not delete every cached attachment");
                }
                media.forget_media();
            }
            let stats = crate::backend::media_files::measure_media(&dir)
                .inspect_err(|_| log::warn!("could not measure the attachment cache"))
                .ok()
                .map(|stats| crate::model::StorageStats {
                    replica_bytes: crate::remote::replica::footprint(&dirs),
                    ..stats
                });
            let _ = events.send(Event::StorageStats {
                stats,
                token,
                cleared: clear,
            });
            waker.wake();
        });
    }

    /// A copy the window names is gone from disk: it is forgotten and
    /// fetched again, from the server's copy if it still has one.
    fn missing(
        &self,
        chat: crate::model::ChatId,
        message: String,
        card: Option<usize>,
        path: &std::path::Path,
    ) {
        if !matches!(path.try_exists(), Ok(false)) {
            return;
        }
        self.media.forget(path);
        if let Some(queue) = self.reroute.upgrade() {
            let _ = queue.send(Command::Download {
                manual: false,
                card,
                chat,
                message,
            });
        }
    }

    fn make_sticker(
        &self,
        source: std::path::PathBuf,
        crop: crate::model::StickerCrop,
        transparent: bool,
        emojis: Vec<String>,
        chat: Option<crate::model::ChatId>,
        quoting: Option<crate::model::ReplyTarget>,
    ) {
        let (events, waker, locale) = (self.events.clone(), self.waker.clone(), self.locale);
        let reroute = self.reroute.clone();
        let dir = self.dirs.sticker_cache_dir().join("made");
        tokio::task::spawn_blocking(move || {
            let made = std::fs::read(&source)
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    crate::backend::sticker_maker::make(&bytes, crop, transparent, &emojis)
                })
                .and_then(|sticker| {
                    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
                    let hash = crate::backend::sticker_store::content_hash(&sticker);
                    let path = dir.join(format!("{hash}.webp"));
                    std::fs::write(&path, sticker).map_err(|error| error.to_string())?;
                    Ok(path)
                });
            let reroute = |command| {
                if let Some(queue) = reroute.upgrade() {
                    let _ = queue.send(command);
                }
            };
            match (made, chat) {
                (Ok(path), Some(chat)) => reroute(Command::SendSticker {
                    chat,
                    path,
                    quoting,
                }),
                (Ok(path), None) => reroute(Command::SaveSticker { path }),
                (Err(error), _) => {
                    let _ = events.send(Event::Error(sticker_not_made(locale, &error)));
                    waker.wake();
                }
            }
        });
    }

    /// The commands that open the desktop's dialogs or reach the updater.
    #[cfg(feature = "gui")]
    fn desktop(&self, command: Command) {
        let (events, waker, locale) = (self.events.clone(), self.waker.clone(), self.locale);
        let state = self.dirs.state.clone();
        let send = move |event: Event| {
            let _ = events.send(event);
            waker.wake();
        };
        if let Command::RemoveWallpaperImage = command {
            crate::wallpaper::remove(&state);
            return;
        }
        let reroute = self.reroute.clone();
        tokio::task::spawn_blocking(move || match command {
            Command::PickFiles { chat, documents } => {
                let paths = rfd::FileDialog::new()
                    .set_title(words(locale, Words::SendToWhatsApp))
                    .pick_files()
                    .unwrap_or_default();
                send(Event::Picked {
                    chat,
                    paths,
                    documents,
                });
            }
            Command::PickStatusImage { token } => {
                let path = rfd::FileDialog::new()
                    .set_title(words(locale, Words::ChooseStatusPicture))
                    .add_filter(words(locale, Words::Images), IMAGES)
                    .pick_file();
                send(Event::StatusImagePicked { token, path });
            }
            Command::PickChatSound(chat) => {
                if let Some(path) = sound_dialog(locale).pick_file() {
                    send(Event::ChatSoundPicked { chat, path });
                }
            }
            Command::PickNotificationSound { mention } => {
                if let Some(path) = sound_dialog(locale).pick_file() {
                    send(Event::NotificationSoundPicked { mention, path });
                }
            }
            Command::PickDownloadFolder => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title(words(locale, Words::ChooseDownloadFolder))
                    .pick_folder()
                {
                    send(Event::DownloadFolderPicked(path));
                }
            }
            Command::PickWallpaperImage => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title(words(locale, Words::ChooseWallpaper))
                    .add_filter(words(locale, Words::Images), IMAGES)
                    .pick_file()
                {
                    send(Event::WallpaperImagePicked(crate::wallpaper::import(
                        &path, &state,
                    )));
                }
            }
            Command::PickStickerPicture => {
                let Some(path) = rfd::FileDialog::new()
                    .set_title(words(locale, Words::MakeASticker))
                    .add_filter(
                        words(locale, Words::Pictures),
                        &["png", "jpg", "jpeg", "webp", "gif"],
                    )
                    .pick_file()
                else {
                    return;
                };
                let read = std::fs::read(&path)
                    .map_err(|error| error.to_string())
                    .and_then(|bytes| crate::backend::sticker_maker::inspect(&bytes));
                send(match read {
                    Ok((width, height, transparent)) => Event::StickerPicture {
                        path,
                        width,
                        height,
                        transparent,
                    },
                    Err(error) => Event::Error(sticker_failure(locale, &error)),
                });
            }
            Command::OpenLog(path) => {
                if let Err(error) = crate::opener::open_or_reveal(locale, &path) {
                    send(Event::Error(error));
                }
            }
            Command::SaveAttachmentAs { source, name } => {
                if let Some(event) = save_attachment_as(locale, &source, &name) {
                    send(event);
                }
            }
            Command::SaveAttachments { files } => {
                if let Some(event) = save_attachments(locale, files) {
                    send(event);
                }
            }
            Command::ShowFileInFolder {
                chat,
                message,
                path,
            } => match crate::opener::show_in_folder(&path) {
                Ok(()) => {}
                Err(crate::opener::RevealError::Missing) => {
                    if let Some(queue) = reroute.upgrade() {
                        let _ = queue.send(Command::AttachmentMissing {
                            chat,
                            message,
                            card: None,
                            path,
                        });
                    }
                    send(Event::Error(words(locale, Words::FileGoneHere)));
                }
                Err(crate::opener::RevealError::Other(error)) => send(Event::Error(error)),
            },
            Command::CheckForUpdates => {
                match crate::updates::updater().and_then(|updater| updater.check()) {
                    Ok(Some(release)) => send(Event::UpdateAvailable {
                        version: release.version,
                        url: release.url,
                    }),
                    Ok(None) => log::debug!("this is the newest release"),
                    Err(error) => log::debug!("could not check for a newer release: {error:#}"),
                }
            }
            Command::InspectUpdate => {
                let result = crate::updates::updater()
                    .map_err(|error| format!("{error:#}"))
                    .and_then(|updater| {
                        updater.installation().map_err(|reason| reason.to_string())
                    });
                send(Event::UpdateSupport(result));
            }
            Command::DownloadUpdate { release, source } => {
                let result = crate::updates::updater()
                    .and_then(|updater| {
                        updater
                            .with_source(source)
                            .download(&release, |received, total| {
                                send(Event::UpdateProgress { received, total });
                            })
                    })
                    .map(Box::new)
                    .map_err(|error| format!("{error:#}"));
                send(Event::UpdateDownloaded(result));
            }
            Command::InstallUpdate {
                prepared,
                arguments,
            } => {
                let result = crate::updates::updater()
                    .and_then(|updater| updater.handoff(*prepared, arguments))
                    .map_err(|error| format!("{error:#}"));
                send(Event::UpdateInstalling(result));
            }
            _ => {}
        });
    }
}

/// The pictures a dialog offers.
#[cfg(feature = "gui")]
const IMAGES: &[&str] = &["jpg", "jpeg", "png", "webp", "gif"];

/// The dialog that picks a notification sound.
#[cfg(feature = "gui")]
fn sound_dialog(locale: Locale) -> rfd::FileDialog {
    rfd::FileDialog::new()
        .set_title(words(locale, Words::ChooseNotificationSound))
        .add_filter(words(locale, Words::Audio), &["wav", "mp3", "ogg", "oga"])
}

/// Asks where to save a copy of an attachment and copies it there, with
/// the local worker's dialog and words. `None` when the dialog was
/// cancelled.
#[cfg(feature = "gui")]
fn save_attachment_as(locale: Locale, source: &std::path::Path, name: &str) -> Option<Event> {
    let mut dialog = rfd::FileDialog::new()
        .set_title(words(locale, Words::SaveAttachment))
        .set_file_name(name);
    if let Some(downloads) = directories::UserDirs::new()
        .and_then(|dirs| dirs.download_dir().map(std::path::Path::to_path_buf))
    {
        dialog = dialog.set_directory(downloads);
    }
    let target = dialog.save_file()?;
    Some(
        match crate::backend::media_files::copy_unless_same_file(source, &target) {
            Ok(()) => Event::Info(words(locale, Words::SavedFile).replacen(
                "{}",
                &target.file_name().map_or_else(
                    || name.to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                ),
                1,
            )),
            Err(error) => Event::Error(
                words(locale, Words::SaveFailed).replace("{error}", &error.to_string()),
            ),
        },
    )
}

/// Asks for a folder and saves every attachment of an album into it, with
/// the local worker's dialog and words. `None` when the dialog was
/// cancelled.
#[cfg(feature = "gui")]
fn save_attachments(locale: Locale, files: Vec<(std::path::PathBuf, String)>) -> Option<Event> {
    let mut dialog = rfd::FileDialog::new().set_title(words(locale, Words::SaveAlbum));
    if let Some(downloads) = directories::UserDirs::new()
        .and_then(|dirs| dirs.download_dir().map(std::path::Path::to_path_buf))
    {
        dialog = dialog.set_directory(downloads);
    }
    let folder = dialog.pick_folder()?;
    let mut saved = 0usize;
    let mut failed = Vec::new();
    for (source, name) in files {
        match crate::backend::media_files::save_album_copy(&source, &folder, &name) {
            Ok(_) => saved += 1,
            Err(error) => failed.push(format!("{name}: {error}")),
        }
    }
    let saved_words = words(locale, Words::AlbumSaved).replace("{saved}", &saved.to_string());
    Some(if failed.is_empty() {
        Event::Info(saved_words)
    } else {
        Event::Error(crate::i18n::fill(
            &words(locale, Words::AlbumPartlySaved),
            &[
                ("saved", &saved.to_string()),
                ("failed", &failed.len().to_string()),
                ("names", &failed.join("; ")),
            ],
        ))
    })
}
