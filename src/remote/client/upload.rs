//! Sending the files a remote account's actions name (ADR-008, step 3.4).
//!
//! A command that names files this computer holds (attachments, a sticker
//! the server does not have, a new group's picture, a status picture) waits
//! here while each file is uploaded: an `Upload` request with the file's
//! name and length, then, once the server answers `UploadReady`, the file in
//! chunks read from disk a chunk at a time on a blocking thread, never whole
//! in memory. When every file is `Uploaded`, the command is converted with
//! the upload ids and sent as the action it is.
//!
//! Each attachment of a `SendFiles` has a strip above the composer while it
//! goes to the server, with the strip's own gate: cancelling it cancels the
//! uploads and the send, as a local upload's cancel does. The server's own
//! strip follows while it sends the file on to WhatsApp. A refusal
//! (`TooLarge`, `StoreFull`, `UploadBroken`), an unreadable file or a lost
//! connection ends the send as a refused one: attachments go back to the
//! composer with a toast, a status post or a new group fails as it would
//! have, and nothing is retried (ADR-009).
//!
//! Like fetching, this module decides and the connection sends. Logs carry
//! request and upload ids and sizes, never a file name or path.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::sync::mpsc;

use super::fetch::Effect;
use crate::backend::{Command, Event, Refusal, Unsent};
use crate::i18n::Locale;
use crate::model::{ChatId, UploadGate};
use crate::new_group::CreateFailure;
use crate::remote::codec::{BLOB_CHUNK, BlobChunk};
use crate::remote::convert::{MediaCache, Uploads};
use crate::remote::wire::{
    BlobRequest, Cancel, Frame, RemoteAccountId, ReplyBody, Request, RequestBody, RequestFailure,
    RequestId, UploadId,
};
use crate::util::{Words, words};

/// How many chunks read from disk wait for the connection, for all uploads.
pub(super) const READ_AHEAD: usize = 4;
/// Strip ids of uploads to the server start here, far above the ids the
/// server's worker gives its own strips.
const STRIP_BASE: u64 = 1 << 48;
/// The most uploads remembered for a refused send to hand back.
const MAX_SENT: usize = 256;

/// A chunk read from disk for an upload, or why reading stopped.
pub(super) struct ReadChunk {
    request: RequestId,
    chunk: Option<BlobChunk>,
}

/// The files a command sends that the server does not hold yet.
pub(super) fn files_to_upload(command: &Command, cache: &dyn MediaCache) -> Vec<PathBuf> {
    match command {
        Command::SendFiles { paths, .. } => paths.clone(),
        Command::SendSticker { path, .. } | Command::SaveSticker { path } => {
            if cache.blob_of(path).is_some() {
                Vec::new()
            } else {
                vec![path.clone()]
            }
        }
        Command::CreateGroup {
            picture: Some(path),
            ..
        } => vec![path.clone()],
        Command::SendStatusImage { path, .. } => vec![path.clone()],
        _ => Vec::new(),
    }
}

/// The uploads a conversion names: those finished for the command being
/// converted, and the ones sent lately, for a refused send to hand back.
#[derive(Default)]
pub(crate) struct UploadBook {
    ready: HashMap<PathBuf, UploadId>,
    sent: VecDeque<(UploadId, PathBuf)>,
}

impl UploadBook {
    /// The uploads of the command about to be converted.
    pub(super) fn prepare(&mut self, uploads: HashMap<PathBuf, UploadId>) {
        self.ready = uploads;
    }

    /// The command was converted: its uploads are remembered as sent.
    pub(super) fn settle(&mut self) {
        for (path, upload) in self.ready.drain() {
            if self.sent.len() >= MAX_SENT {
                self.sent.pop_front();
            }
            self.sent.push_back((upload, path));
        }
    }
}

impl Uploads for UploadBook {
    fn upload(&mut self, path: &Path) -> Option<UploadId> {
        self.ready.get(path).copied()
    }

    // A sticker pack's upload is not built yet.
    fn upload_pack(&mut self, _: &Path) -> Option<Vec<UploadId>> {
        None
    }

    fn path_of(&self, upload: UploadId) -> Option<PathBuf> {
        self.sent
            .iter()
            .find(|(known, _)| *known == upload)
            .map(|(_, path)| path.clone())
    }
}

/// Why a command's uploads ended without it being sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    /// The server refused or broke an upload.
    Server(RequestFailure),
    /// A file could not be read here.
    Unreadable,
    /// The connection went away.
    NotConnected,
    /// The person cancelled.
    Cancelled,
}

/// One file of a command, on its way.
struct File {
    path: PathBuf,
    size: u64,
    request: RequestId,
    upload: Option<UploadId>,
    sent: u64,
    stored: bool,
    stop: Arc<AtomicBool>,
    strip: Option<Strip>,
}

/// A file's strip above the composer.
struct Strip {
    id: u64,
    gate: UploadGate,
    chat: ChatId,
    name: String,
    percent: u8,
}

/// A command waiting for its files.
struct Outgoing {
    account: RemoteAccountId,
    command: Command,
    files: Vec<File>,
}

/// Every command waiting for its uploads on one link.
pub(super) struct Sending {
    outgoing: Vec<Outgoing>,
    reads: mpsc::Sender<ReadChunk>,
}

impl Sending {
    /// Uploads that read their chunks into `reads`.
    pub(super) fn new(reads: mpsc::Sender<ReadChunk>) -> Self {
        Self {
            outgoing: Vec::new(),
            reads,
        }
    }

    /// Whether a strip's gate needs watching.
    pub(super) fn is_active(&self) -> bool {
        !self.outgoing.is_empty()
    }

    /// Starts uploading `paths` for `command`.
    pub(super) fn start(
        &mut self,
        account: &RemoteAccountId,
        command: Command,
        paths: Vec<PathBuf>,
        locale: Locale,
        next_request: &mut u64,
    ) -> Vec<Effect> {
        static NEXT_STRIP: AtomicU64 = AtomicU64::new(STRIP_BASE);
        let strips_for = match &command {
            Command::SendFiles { chat, .. } => Some(chat.clone()),
            _ => None,
        };
        let mut effects = Vec::new();
        let mut files = Vec::new();
        for path in paths {
            let size = std::fs::metadata(&path)
                .ok()
                .filter(|metadata| metadata.is_file())
                .map(|metadata| metadata.len());
            let Some(size) = size else {
                let mut outgoing = Outgoing {
                    account: account.clone(),
                    command,
                    files,
                };
                // Nothing was asked yet for this file; the others stop.
                effects.extend(end(&mut outgoing, Ended::Unreadable, locale, true));
                return effects;
            };
            let name = file_name(&path);
            let request = RequestId(*next_request);
            *next_request += 1;
            log::debug!("request {}: uploading {size} bytes", request.0);
            effects.push(Effect::Frame(Frame::Request(Request {
                id: request,
                account: None,
                body: RequestBody::Blob(BlobRequest::Upload {
                    name: name.clone(),
                    size,
                }),
            })));
            let strip = strips_for.as_ref().map(|chat| Strip {
                id: NEXT_STRIP.fetch_add(1, Ordering::Relaxed),
                gate: UploadGate::default(),
                chat: chat.clone(),
                name,
                percent: 0,
            });
            if let Some(strip) = &strip {
                effects.push(Effect::Emit(account.clone(), strip_event(strip)));
            }
            files.push(File {
                path,
                size,
                request,
                upload: None,
                sent: 0,
                stored: false,
                stop: Arc::new(AtomicBool::new(false)),
                strip,
            });
        }
        self.outgoing.push(Outgoing {
            account: account.clone(),
            command,
            files,
        });
        effects
    }

    fn find(&mut self, request: RequestId) -> Option<(usize, usize)> {
        self.outgoing.iter().enumerate().find_map(|(at, outgoing)| {
            outgoing
                .files
                .iter()
                .position(|file| file.request == request)
                .map(|file| (at, file))
        })
    }

    /// Takes the server's answer to request `id`, if it is an upload's.
    pub(super) fn reply(
        &mut self,
        id: RequestId,
        body: &ReplyBody,
        locale: Locale,
    ) -> Option<Vec<Effect>> {
        let (at, index) = self.find(id)?;
        let effects = match body {
            ReplyBody::UploadReady { upload } => {
                let file = &mut self.outgoing[at].files[index];
                file.upload = Some(*upload);
                read(file, *upload, self.reads.clone());
                Vec::new()
            }
            ReplyBody::Uploaded { upload } => {
                log::debug!("request {}: upload {} stored", id.0, upload.0);
                let file = &mut self.outgoing[at].files[index];
                file.stored = true;
                file.upload = Some(*upload);
                if self.outgoing[at].files.iter().all(|file| file.stored) {
                    let outgoing = self.outgoing.remove(at);
                    let mut effects: Vec<Effect> = outgoing
                        .files
                        .iter()
                        .filter_map(|file| file.strip.as_ref())
                        .map(|strip| {
                            Effect::Emit(
                                outgoing.account.clone(),
                                Event::UploadEnded { id: strip.id },
                            )
                        })
                        .collect();
                    let uploads = outgoing
                        .files
                        .iter()
                        .filter_map(|file| Some((file.path.clone(), file.upload?)))
                        .collect();
                    effects.push(Effect::Send {
                        account: outgoing.account,
                        command: Box::new(outgoing.command),
                        uploads,
                    });
                    effects
                } else {
                    Vec::new()
                }
            }
            // Cancelled here: already ended.
            ReplyBody::Cancelled => Vec::new(),
            ReplyBody::Failed(failure) => {
                log::debug!("request {}: an upload failed: {failure:?}", id.0);
                let mut outgoing = self.outgoing.remove(at);
                outgoing.files[index].request = RequestId(0);
                end(&mut outgoing, Ended::Server(*failure), locale, true)
            }
            _ => Vec::new(),
        };
        Some(effects)
    }

    /// Takes a chunk read from disk: sends it while its upload goes on.
    pub(super) fn read_done(&mut self, read: ReadChunk, locale: Locale) -> Vec<Effect> {
        let Some((at, index)) = self.find(read.request) else {
            return Vec::new();
        };
        let Some(chunk) = read.chunk else {
            log::debug!("request {}: the file could not be read", read.request.0);
            let mut outgoing = self.outgoing.remove(at);
            return end(&mut outgoing, Ended::Unreadable, locale, true);
        };
        // A cancel is heard at the next chunk, before it goes.
        let cancelled = self.outgoing[at].files.iter().any(|file| {
            file.strip
                .as_ref()
                .is_some_and(|strip| strip.gate.is_cancelled())
        });
        if cancelled {
            let mut outgoing = self.outgoing.remove(at);
            log::debug!("an upload was cancelled");
            return end(&mut outgoing, Ended::Cancelled, locale, true);
        }
        let account = self.outgoing[at].account.clone();
        let file = &mut self.outgoing[at].files[index];
        file.sent = chunk.offset + chunk.bytes.len() as u64;
        let mut effects = vec![Effect::Blob(chunk)];
        if let Some(strip) = &mut file.strip {
            let percent = file
                .sent
                .saturating_mul(100)
                .checked_div(file.size)
                .unwrap_or(100)
                .min(100) as u8;
            if percent != strip.percent {
                strip.percent = percent;
                effects.push(Effect::Emit(account, strip_event(strip)));
            }
        }
        effects
    }

    /// Cancels the commands whose strip the person cancelled.
    pub(super) fn watch(&mut self, locale: Locale) -> Vec<Effect> {
        let mut effects = Vec::new();
        let mut index = 0;
        while index < self.outgoing.len() {
            let cancelled = self.outgoing[index].files.iter().any(|file| {
                file.strip
                    .as_ref()
                    .is_some_and(|strip| strip.gate.is_cancelled())
            });
            if cancelled {
                let mut outgoing = self.outgoing.remove(index);
                log::debug!("an upload was cancelled");
                effects.extend(end(&mut outgoing, Ended::Cancelled, locale, true));
            } else {
                index += 1;
            }
        }
        effects
    }

    /// The connection is gone: every command waiting fails, as an action
    /// taken offline does.
    pub(super) fn lost(&mut self, locale: Locale) -> Vec<Effect> {
        std::mem::take(&mut self.outgoing)
            .into_iter()
            .flat_map(|mut outgoing| end(&mut outgoing, Ended::NotConnected, locale, false))
            .collect()
    }

    /// The account left the window: its uploads stop without a word.
    pub(super) fn forget(&mut self, account: &RemoteAccountId) -> Vec<Effect> {
        let mut effects = Vec::new();
        let mut index = 0;
        while index < self.outgoing.len() {
            if self.outgoing[index].account == *account {
                let mut outgoing = self.outgoing.remove(index);
                for file in &outgoing.files {
                    file.stop.store(true, Ordering::SeqCst);
                    if !file.stored {
                        effects.push(Effect::Frame(Frame::Cancel(Cancel { id: file.request })));
                    }
                }
                outgoing.files.clear();
            } else {
                index += 1;
            }
        }
        effects
    }
}

/// The file's name as a document is sent under; never logged.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "file".to_owned())
}

fn strip_event(strip: &Strip) -> Event {
    Event::UploadProgress {
        id: strip.id,
        gate: strip.gate.clone(),
        chat: strip.chat.clone(),
        name: strip.name.clone(),
        percent: strip.percent,
        seconds_left: None,
    }
}

/// Reads `file` as chunks of `upload` on a blocking thread, as fast as the
/// connection takes them.
fn read(file: &File, upload: UploadId, reads: mpsc::Sender<ReadChunk>) {
    let (path, size, request, stop) = (
        file.path.clone(),
        file.size,
        file.request,
        file.stop.clone(),
    );
    tokio::task::spawn_blocking(move || {
        let send =
            |chunk: Option<BlobChunk>| reads.blocking_send(ReadChunk { request, chunk }).is_ok();
        let Ok(mut input) = std::fs::File::open(&path) else {
            send(None);
            return;
        };
        let mut offset = 0u64;
        loop {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let want = (size - offset).min(BLOB_CHUNK as u64) as usize;
            let mut bytes = vec![0; want];
            if input.read_exact(&mut bytes).is_err() {
                send(None);
                return;
            }
            let chunk = BlobChunk {
                stream: upload.0,
                offset,
                total: Some(size),
                extension: None,
                bytes,
            };
            offset += want as u64;
            if !send(Some(chunk)) || offset >= size {
                return;
            }
        }
    });
}

/// Ends a command's uploads short of sending it: stops the reading, cancels
/// what the server still holds open when `connected`, closes the strips,
/// and tells the window as a refused send of that kind.
fn end(outgoing: &mut Outgoing, ended: Ended, locale: Locale, connected: bool) -> Vec<Effect> {
    let account = outgoing.account.clone();
    let mut effects = Vec::new();
    for file in &outgoing.files {
        file.stop.store(true, Ordering::SeqCst);
        if connected && !file.stored && file.request != RequestId(0) {
            effects.push(Effect::Frame(Frame::Cancel(Cancel { id: file.request })));
        }
        if let Some(strip) = &file.strip {
            effects.push(Effect::Emit(
                account.clone(),
                Event::UploadEnded { id: strip.id },
            ));
        }
    }
    if ended == Ended::Cancelled {
        return effects;
    }
    let text = match ended {
        Ended::Server(RequestFailure::TooLarge) => words(locale, Words::UploadTooLarge),
        Ended::Server(RequestFailure::StoreFull) => words(locale, Words::ServerStoreFull),
        Ended::NotConnected => words(locale, Words::ServerNotConnected),
        _ => words(locale, Words::UploadFailed),
    };
    let command = std::mem::replace(&mut outgoing.command, Command::Shutdown);
    let event = match command {
        Command::SendFiles {
            chat,
            paths,
            documents,
            view_once,
            caption,
            quoting,
            ..
        } => Event::SendRefused {
            chat,
            quoting,
            unsent: Unsent::Files {
                paths,
                documents,
                view_once,
                caption,
            },
            reason: refusal(ended),
        },
        Command::SendSticker { chat, quoting, .. } => Event::SendRefused {
            chat,
            quoting,
            unsent: Unsent::Sticker,
            reason: refusal(ended),
        },
        Command::SendStatusImage { attempt, .. } => Event::StatusFailed {
            attempt,
            error: text,
        },
        Command::CreateGroup { request, .. } => Event::GroupCreated {
            request,
            result: Err(match ended {
                Ended::NotConnected => CreateFailure::Offline,
                _ => CreateFailure::Failed,
            }),
        },
        _ => Event::Error(text),
    };
    effects.push(Effect::Emit(account, event));
    effects
}

/// How a refused send names the failure.
fn refusal(ended: Ended) -> Refusal {
    match ended {
        Ended::Server(RequestFailure::TooLarge) => Refusal::TooLargeForServer,
        _ => Refusal::NotUploaded,
    }
}
