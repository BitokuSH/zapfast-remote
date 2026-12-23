//! Fetching the server's files into a remote account's cache (ADR-008,
//! step 3.4).
//!
//! An event that names a file the cache lacks is held back ([`Parked`]) and
//! its blobs are fetched; once every one is here (or has failed) the link
//! converts it again and the window gets it with local paths, as a local
//! account's event. A row that names a file the server holds goes to the
//! window at once without its path; within the automatic download rule, with
//! the window's setting on, its copy is fetched by itself, and the window
//! gets the path through the same `Media`, `Motion` or `Statuses` event a
//! download ends with. Documents and bigger ones wait until the person asks,
//! also when another desktop's click brought them to the server: the `Download` the window then sends is
//! answered here from the server's copy, and goes to the server only when
//! that copy is gone.
//!
//! At most [`MAX_FETCHES`] run at once, the server's limit for a
//! connection; the rest wait in order. The server may still be counting a
//! fetch whose last chunk has arrived, so a `Busy` answer puts the fetch
//! back for a moment. Chunks are written to a staging file as they come,
//! never gathered in memory, and the copy is renamed into place once whole.
//! Each chunk of an attachment moves its ring (`DownloadProgress`).
//! A connection lost mid-fetch puts the fetch back at the front, to start
//! again on the next connection. A message deleted or a chat removed
//! cancels its fetches, and so does an account leaving the window.
//!
//! This module decides; it sends nothing itself. Each step returns the
//! [`Effect`]s the connection carries out. Logs carry request ids and sizes,
//! never a blob's chat, message or file name.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::media::{ClientMedia, Slot};
use crate::backend::{Command, Event};
use crate::model::ATTACHMENT_DOWNLOAD_LIMIT;
use crate::remote::codec::{BlobChunk, plain_extension};
use crate::remote::wire::{
    BlobKind, BlobRef, BlobRequest, Broadcast, Cancel, Frame, RemoteAccountId, ReplyBody, Request,
    RequestBody, RequestFailure, RequestId, UploadId,
};

/// How many fetches run at once: the server's limit for one connection.
pub(super) const MAX_FETCHES: usize = 8;
/// The first wait after a `Busy` answer; each further one waits longer.
const BUSY_RETRY: Duration = Duration::from_millis(50);
/// The longest wait after a `Busy` answer.
const BUSY_RETRY_MAX: Duration = Duration::from_secs(2);
/// How many `Busy` answers a fetch takes before it fails.
const MAX_BUSY: u32 = 60;
/// The most fetches waiting; past it the oldest automatic ones go.
const MAX_QUEUE: usize = 4096;
/// The most events held back for their files.
const MAX_PARKED: usize = 1024;
/// The most files remembered as held by the server.
const MAX_HELD: usize = 8192;
/// How long a profile picture checked against the server is taken as it
/// is without asking again.
const REVALIDATE_AFTER: Duration = Duration::from_secs(60);

/// An event that waits for files: a notice, or a reply.
#[derive(Debug)]
pub(super) enum Parked {
    Broadcast(Broadcast),
    Reply(ReplyBody),
}

/// Why a fetch gave no copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// The server refused or failed it.
    Server(RequestFailure),
    /// The file is longer than an automatic fetch takes.
    TooLarge,
    /// The copy could not be written here, or the chunks did not fit.
    Local,
}

impl Failure {
    /// Whether the server's copy is gone, so asking the server to download
    /// the file again may still give one.
    fn copy_gone(self) -> bool {
        matches!(
            self,
            Self::Server(RequestFailure::BlobGone | RequestFailure::UnknownBlob)
        )
    }
}

/// What the connection does after a step.
#[derive(Debug)]
pub(super) enum Effect {
    /// Send this frame.
    Frame(Frame),
    /// Hand this event to the account's window.
    Emit(RemoteAccountId, Event),
    /// A failed fetch of a message's file, for its bubble's retry.
    Failed(RemoteAccountId, BlobRef, Failure),
    /// Every file `parked` waited for is here or failed (`failed`): convert
    /// it again and hand it to the window.
    Deliver {
        account: RemoteAccountId,
        parked: Parked,
        failed: Vec<BlobRef>,
    },
    /// The server's copy is gone: send this command to the server after all.
    Ask(RemoteAccountId, Command),
    /// A status's file is here: hand the window the account's statuses
    /// again.
    Statuses(RemoteAccountId),
    /// Send this chunk of an upload.
    Blob(BlobChunk),
    /// Every file `command` sends is on the server: convert it with
    /// `uploads` and send it.
    Send {
        account: RemoteAccountId,
        command: Box<Command>,
        uploads: HashMap<PathBuf, UploadId>,
    },
}

/// A fetch to run.
struct Job {
    account: RemoteAccountId,
    media: ClientMedia,
    blob: BlobRef,
    /// The most bytes it may take; `None` for a file the server already
    /// fetched for someone, or the person asked for.
    limit: Option<u64>,
    /// Whether a copy exists and the fetch only checks it is current.
    revalidate: bool,
    busy: u32,
    not_before: Instant,
}

/// A fetch under way.
struct Running {
    job: Job,
    slot: Option<Slot>,
    file: Option<std::fs::File>,
    received: u64,
    total: Option<u64>,
    percent: Option<u8>,
    /// Cancelled here: its remaining chunks and its answer are dropped.
    cancelled: bool,
}

impl Running {
    fn discard(&mut self) {
        self.file = None;
        if let Some(slot) = self.slot.take() {
            let _ = std::fs::remove_file(&slot.staging);
        }
    }
}

/// An event held back for its files.
struct Park {
    account: RemoteAccountId,
    parked: Parked,
    waiting: HashSet<BlobRef>,
    failed: Vec<BlobRef>,
}

/// A row's file the window is waiting for.
struct RowWait {
    account: RemoteAccountId,
    /// The person asked for it (`Some(manual)` of their `Download`): the
    /// server is asked to download it again if its copy is gone.
    asked: Option<bool>,
}

/// Every fetch of one link.
#[derive(Default)]
pub(super) struct Fetches {
    queue: VecDeque<Job>,
    running: HashMap<RequestId, Running>,
    parked: Vec<Park>,
    rows: HashMap<BlobRef, RowWait>,
    /// Files the server holds that rows named, fetched when asked.
    held: HashSet<BlobRef>,
    /// Profile pictures checked against the server lately.
    validated: HashMap<BlobRef, Instant>,
}

impl Fetches {
    /// Whether `blob` is being fetched or waits to be.
    pub(super) fn is_wanted(&self, blob: &BlobRef) -> bool {
        self.running
            .values()
            .any(|running| running.job.blob == *blob)
            || self.queue.iter().any(|job| job.blob == *blob)
    }

    /// Whether a row named `blob` as a file the server holds.
    pub(super) fn is_held(&self, blob: &BlobRef) -> bool {
        self.held.contains(blob)
    }

    /// Whether a fetch waits to start; the connection then looks again
    /// soon.
    pub(super) fn is_waiting(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Fetches `blob` unless it already is. A request with no limit lifts
    /// the limit of one waiting.
    fn want(
        &mut self,
        account: &RemoteAccountId,
        media: &ClientMedia,
        blob: &BlobRef,
        limit: Option<u64>,
        revalidate: bool,
    ) {
        if let Some(job) = self.queue.iter_mut().find(|job| job.blob == *blob) {
            if limit.is_none() {
                job.limit = None;
            }
            return;
        }
        if self
            .running
            .values()
            .any(|running| running.job.blob == *blob && !running.cancelled)
        {
            return;
        }
        if self.queue.len() >= MAX_QUEUE
            && let Some(oldest) = self.queue.iter().position(|job| job.limit.is_some())
        {
            let dropped = self.queue.remove(oldest);
            log::debug!("a fetch waiting too long was dropped");
            drop(dropped);
        }
        self.queue.push_back(Job {
            account: account.clone(),
            media: media.clone(),
            blob: blob.clone(),
            limit,
            revalidate,
            busy: 0,
            not_before: Instant::now(),
        });
    }

    /// Holds `parked` back until `blobs` are fetched.
    pub(super) fn park(
        &mut self,
        account: &RemoteAccountId,
        media: &ClientMedia,
        parked: Parked,
        blobs: Vec<BlobRef>,
    ) {
        if self.parked.len() >= MAX_PARKED {
            self.parked.remove(0);
            log::debug!("an event waiting for files was dropped");
        }
        for blob in &blobs {
            self.want(account, media, blob, None, false);
        }
        self.parked.push(Park {
            account: account.clone(),
            parked,
            waiting: blobs.into_iter().collect(),
            failed: Vec::new(),
        });
    }

    /// Checks a cached profile picture against the server, unless it was
    /// lately.
    pub(super) fn revalidate(
        &mut self,
        account: &RemoteAccountId,
        media: &ClientMedia,
        blob: &BlobRef,
    ) {
        let now = Instant::now();
        self.validated
            .retain(|_, at| now.duration_since(*at) < REVALIDATE_AFTER);
        if self.validated.contains_key(blob) || self.is_wanted(blob) {
            return;
        }
        self.validated.insert(blob.clone(), now);
        self.want(account, media, blob, None, true);
    }

    /// A row named `blob`, held by the server: fetch it now when
    /// `automatic`, else remember it for when the person asks.
    pub(super) fn row(
        &mut self,
        account: &RemoteAccountId,
        media: &ClientMedia,
        blob: BlobRef,
        automatic: bool,
    ) {
        if self.held.len() >= MAX_HELD {
            self.held.clear();
        }
        self.held.insert(blob.clone());
        if automatic {
            self.want(
                account,
                media,
                &blob,
                Some(ATTACHMENT_DOWNLOAD_LIMIT),
                false,
            );
            self.rows.entry(blob).or_insert(RowWait {
                account: account.clone(),
                asked: None,
            });
        }
    }

    /// The person asked for a file the server holds (`manual` as their
    /// `Download` said): fetch it, or wait for the fetch under way.
    pub(super) fn asked(
        &mut self,
        account: &RemoteAccountId,
        media: &ClientMedia,
        blob: BlobRef,
        manual: bool,
    ) {
        let limit = (!manual).then_some(ATTACHMENT_DOWNLOAD_LIMIT);
        self.want(account, media, &blob, limit, false);
        let wait = self.rows.entry(blob).or_insert(RowWait {
            account: account.clone(),
            asked: None,
        });
        wait.asked = Some(manual || wait.asked == Some(true));
    }

    /// Starts waiting fetches while fewer than [`MAX_FETCHES`] run.
    pub(super) fn pump(&mut self, next_request: &mut u64) -> Vec<Effect> {
        let mut effects = Vec::new();
        let now = Instant::now();
        while self.running.len() < MAX_FETCHES {
            let Some(at) = self.queue.iter().position(|job| job.not_before <= now) else {
                break;
            };
            let Some(job) = self.queue.remove(at) else {
                break;
            };
            let id = RequestId(*next_request);
            *next_request += 1;
            log::debug!("request {}: fetching a blob", id.0);
            effects.push(Effect::Frame(Frame::Request(Request {
                id,
                account: Some(job.account.clone()),
                body: RequestBody::Blob(BlobRequest::Fetch {
                    blob: job.blob.clone(),
                }),
            })));
            self.running.insert(
                id,
                Running {
                    job,
                    slot: None,
                    file: None,
                    received: 0,
                    total: None,
                    percent: None,
                    cancelled: false,
                },
            );
        }
        effects
    }

    /// Takes a chunk of a fetch. A chunk of no fetch, or of one cancelled,
    /// is dropped.
    pub(super) fn chunk(&mut self, chunk: BlobChunk) -> Vec<Effect> {
        let id = RequestId(chunk.stream);
        let Some(running) = self.running.get_mut(&id) else {
            log::debug!("dropped a blob chunk nobody fetched");
            return Vec::new();
        };
        if running.cancelled {
            return Vec::new();
        }
        match take_chunk(running, id, chunk) {
            Ok(Taken::More) => progress(running).into_iter().collect(),
            Ok(Taken::Whole) => {
                let mut running = self.running.remove(&id).expect("running");
                let mut effects: Vec<Effect> = progress(&mut running).into_iter().collect();
                let path = running.slot.take().and_then(|slot| {
                    match running.job.media.commit(&running.job.blob, &slot) {
                        Ok(()) => Some(slot.target),
                        Err(_) => {
                            let _ = std::fs::remove_file(&slot.staging);
                            None
                        }
                    }
                });
                log::debug!("request {}: fetched {} bytes", id.0, running.received);
                let blob = running.job.blob.clone();
                effects.extend(self.finish(&blob, path.ok_or(Failure::Local)));
                effects
            }
            Ok(Taken::Current(path)) => {
                // The copy here is the server's: stop the stream and keep it.
                running.cancelled = true;
                running.discard();
                let blob = running.job.blob.clone();
                let mut effects = vec![Effect::Frame(Frame::Cancel(Cancel { id }))];
                effects.extend(self.finish(&blob, Ok(path)));
                effects
            }
            Err(failure) => {
                log::debug!("request {}: a fetch failed here: {failure:?}", id.0);
                running.cancelled = true;
                running.discard();
                let blob = running.job.blob.clone();
                let mut effects = vec![Effect::Frame(Frame::Cancel(Cancel { id }))];
                effects.extend(self.finish(&blob, Err(failure)));
                effects
            }
        }
    }

    /// Takes the server's answer to request `id`, if it is a fetch's.
    pub(super) fn reply(&mut self, id: RequestId, body: &ReplyBody) -> Option<Vec<Effect>> {
        let mut running = self.running.remove(&id)?;
        running.discard();
        if running.cancelled {
            return Some(Vec::new());
        }
        let failure = match body {
            ReplyBody::Failed(RequestFailure::Busy) if running.job.busy < MAX_BUSY => {
                let mut job = running.job;
                job.busy += 1;
                job.not_before =
                    Instant::now() + BUSY_RETRY.saturating_mul(job.busy).min(BUSY_RETRY_MAX);
                log::debug!("request {}: the server was busy, fetching again soon", id.0);
                self.queue.push_front(job);
                return Some(Vec::new());
            }
            ReplyBody::Failed(failure) => Failure::Server(*failure),
            // A fetch is answered only by its chunks or a failure.
            _ => Failure::Local,
        };
        log::debug!("request {}: a fetch failed: {failure:?}", id.0);
        let blob = running.job.blob.clone();
        Some(self.finish(&blob, Err(failure)))
    }

    /// The connection is gone: every fetch under way starts again, first, on
    /// the next one.
    pub(super) fn lost(&mut self) {
        let mut running: Vec<(RequestId, Running)> = self.running.drain().collect();
        running.sort_by_key(|(id, _)| std::cmp::Reverse(*id));
        for (_, mut fetch) in running {
            fetch.discard();
            if !fetch.cancelled {
                fetch.job.not_before = Instant::now();
                self.queue.push_front(fetch.job);
            }
        }
    }

    /// Cancels every fetch of a blob `which` picks, and forgets the events
    /// and rows waiting for one.
    pub(super) fn cancel_where(&mut self, which: impl Fn(&BlobRef) -> bool) -> Vec<Effect> {
        self.queue.retain(|job| !which(&job.blob));
        let mut effects = Vec::new();
        for (id, running) in &mut self.running {
            if !running.cancelled && which(&running.job.blob) {
                log::debug!("request {}: fetch cancelled", id.0);
                running.cancelled = true;
                running.discard();
                effects.push(Effect::Frame(Frame::Cancel(Cancel { id: *id })));
            }
        }
        self.parked.retain(|park| !park.waiting.iter().any(&which));
        self.rows.retain(|blob, _| !which(blob));
        self.held.retain(|blob| !which(blob));
        effects
    }

    /// A fetch ended: the events and rows waiting for its blob go on.
    fn finish(&mut self, blob: &BlobRef, result: Result<PathBuf, Failure>) -> Vec<Effect> {
        let mut effects = Vec::new();
        if matches!(blob.kind, BlobKind::Avatar { .. }) && result.is_ok() {
            self.validated.insert(blob.clone(), Instant::now());
        }
        let mut index = 0;
        while index < self.parked.len() {
            let park = &mut self.parked[index];
            if park.waiting.remove(blob) {
                if result.is_err() {
                    park.failed.push(blob.clone());
                }
                if park.waiting.is_empty() {
                    let park = self.parked.remove(index);
                    effects.push(Effect::Deliver {
                        account: park.account,
                        parked: park.parked,
                        failed: park.failed,
                    });
                    continue;
                }
            }
            index += 1;
        }
        if let Some(wait) = self.rows.remove(blob) {
            match result {
                Ok(path) => match update(blob, Ok(path)) {
                    Some(event) => effects.push(Effect::Emit(wait.account, event)),
                    None if blob.kind == BlobKind::StatusMedia => {
                        effects.push(Effect::Statuses(wait.account));
                    }
                    None => {}
                },
                Err(failure) if failure.copy_gone() => {
                    self.held.remove(blob);
                    // The server downloads it again, as it would have had
                    // this desktop asked it first.
                    match ask(blob, wait.asked.unwrap_or(false)) {
                        Some(command) => effects.push(Effect::Ask(wait.account, command)),
                        None => effects.push(Effect::Failed(wait.account, blob.clone(), failure)),
                    }
                }
                Err(failure) => effects.push(Effect::Failed(wait.account, blob.clone(), failure)),
            }
        }
        effects
    }
}

/// What a chunk did to its fetch.
enum Taken {
    More,
    Whole,
    /// The first chunk says the copy here is current.
    Current(PathBuf),
}

fn take_chunk(running: &mut Running, id: RequestId, chunk: BlobChunk) -> Result<Taken, Failure> {
    let total = chunk.total.ok_or(Failure::Local)?;
    if running.total.is_some_and(|known| known != total) || chunk.offset != running.received {
        return Err(Failure::Local);
    }
    if running.total.is_none() {
        if running.job.limit.is_some_and(|limit| total > limit) {
            return Err(Failure::TooLarge);
        }
        if running.job.revalidate
            && let Some((path, length)) = running.job.media.copy(&running.job.blob)
            && length == total
        {
            return Ok(Taken::Current(path));
        }
        let extension = chunk
            .extension
            .as_deref()
            .filter(|extension| plain_extension(extension));
        let slot = running
            .job
            .media
            .slot(&running.job.blob, total, extension, id.0)
            .map_err(|_| Failure::Local)?;
        let file = std::fs::File::create(&slot.staging).map_err(|_| Failure::Local)?;
        running.slot = Some(slot);
        running.file = Some(file);
        running.total = Some(total);
    }
    let end = running
        .received
        .checked_add(chunk.bytes.len() as u64)
        .filter(|end| *end <= total)
        .ok_or(Failure::Local)?;
    let file = running.file.as_mut().ok_or(Failure::Local)?;
    file.write_all(&chunk.bytes).map_err(|_| Failure::Local)?;
    running.received = end;
    if end < total {
        return Ok(Taken::More);
    }
    file.sync_data().map_err(|_| Failure::Local)?;
    running.file = None;
    Ok(Taken::Whole)
}

/// The ring of an attachment being fetched, when its percent moves.
fn progress(running: &mut Running) -> Option<Effect> {
    let blob = &running.job.blob;
    let chat = blob
        .chat
        .as_ref()
        .filter(|_| blob.kind == BlobKind::Attachment)?;
    let total = running.total.filter(|total| *total > 0)?;
    let percent = (running.received.saturating_mul(100) / total).min(100) as u8;
    if running.percent == Some(percent) {
        return None;
    }
    running.percent = Some(percent);
    Some(Effect::Emit(
        running.job.account.clone(),
        Event::DownloadProgress {
            chat: chat.clone(),
            message: blob.id.clone(),
            percent,
        },
    ))
}

/// The event that hands the window a message's file, as a download ends.
pub(super) fn update(blob: &BlobRef, result: Result<PathBuf, String>) -> Option<Event> {
    let chat = blob.chat.clone()?;
    let message = blob.id.clone();
    match blob.kind {
        BlobKind::Attachment => Some(Event::Media {
            card: None,
            chat,
            message,
            result,
        }),
        BlobKind::CardImage { card } => Some(Event::Media {
            card: Some(card),
            chat,
            message,
            result,
        }),
        BlobKind::MotionClip => Some(Event::Motion {
            chat,
            message,
            result,
        }),
        _ => None,
    }
}

/// The command that asks the server to download a message's file.
fn ask(blob: &BlobRef, manual: bool) -> Option<Command> {
    let chat = blob.chat.clone()?;
    let message = blob.id.clone();
    match blob.kind {
        BlobKind::Attachment => Some(Command::Download {
            manual,
            card: None,
            chat,
            message,
        }),
        BlobKind::CardImage { card } => Some(Command::Download {
            manual,
            card: Some(card),
            chat,
            message,
        }),
        BlobKind::MotionClip => Some(Command::DownloadMotion { chat, message }),
        _ => None,
    }
}

/// The blob of the file a `Download` or `DownloadMotion` asks for.
pub(super) fn asked_blob(account: &RemoteAccountId, command: &Command) -> Option<(BlobRef, bool)> {
    let (chat, message, kind, manual) = match command {
        Command::Download {
            manual,
            card,
            chat,
            message,
        } => (
            chat,
            message,
            card.map_or(BlobKind::Attachment, |card| BlobKind::CardImage { card }),
            *manual,
        ),
        Command::DownloadMotion { chat, message } => (chat, message, BlobKind::MotionClip, true),
        _ => return None,
    };
    Some((
        BlobRef {
            account: account.clone(),
            chat: Some(chat.clone()),
            id: message.clone(),
            kind,
        },
        manual,
    ))
}

/// A notice whose fetches `failed` ended without a copy, as the window can
/// still take it: a download that failed, for its bubble's retry, or the
/// stickers that did arrive. `None` leaves it out: a profile picture keeps
/// the one shown.
pub(super) fn without(body: Broadcast, failed: &[BlobRef], text: &str) -> Option<Broadcast> {
    if failed.is_empty() {
        return Some(body);
    }
    let failed_result = |result: Result<BlobRef, String>| match result {
        Ok(blob) if failed.contains(&blob) => Err(text.to_owned()),
        other => other,
    };
    Some(match body {
        Broadcast::Media {
            card,
            chat,
            message,
            result,
        } => Broadcast::Media {
            card,
            chat,
            message,
            result: failed_result(result),
        },
        Broadcast::Motion {
            chat,
            message,
            result,
        } => Broadcast::Motion {
            chat,
            message,
            result: failed_result(result),
        },
        Broadcast::Avatar { .. } => return None,
        Broadcast::Stickers {
            mut favorites,
            mut recent,
            mut received,
            mut emojis,
        } => {
            favorites.retain(|blob| !failed.contains(blob));
            recent.retain(|blob| !failed.contains(blob));
            received.retain(|blob| !failed.contains(blob));
            emojis.retain(|(blob, _)| !failed.contains(blob));
            Broadcast::Stickers {
                favorites,
                recent,
                received,
                emojis,
            }
        }
        other => other,
    })
}

/// A reply whose fetches `failed`, as the window can still take it.
pub(super) fn reply_without(body: ReplyBody, failed: &[BlobRef], text: &str) -> ReplyBody {
    match body {
        ReplyBody::StickerPackPreview(Ok(_)) if !failed.is_empty() => {
            ReplyBody::StickerPackPreview(Err(text.to_owned()))
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::convert::MediaCache;

    const CHAT: &str = "100000000001@s.whatsapp.net";

    fn account() -> RemoteAccountId {
        RemoteAccountId("1".into())
    }

    fn media(root: &std::path::Path) -> ClientMedia {
        let dirs = crate::paths::AppDirs::under(root).account(&crate::model::AccountId("3".into()));
        ClientMedia::new(account(), &dirs)
    }

    fn blob(id: &str) -> BlobRef {
        BlobRef {
            account: account(),
            chat: Some(CHAT.into()),
            id: id.into(),
            kind: BlobKind::Attachment,
        }
    }

    fn media_notice(id: &str) -> Parked {
        Parked::Broadcast(Broadcast::Media {
            card: None,
            chat: CHAT.into(),
            message: id.into(),
            result: Ok(blob(id)),
        })
    }

    /// The fetch requests among `effects`, by id and blob id.
    fn requests(effects: &[Effect]) -> Vec<(RequestId, String)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Frame(Frame::Request(Request {
                    id,
                    body: RequestBody::Blob(BlobRequest::Fetch { blob }),
                    ..
                })) => Some((*id, blob.id.clone())),
                _ => None,
            })
            .collect()
    }

    /// `effects` without the rings' progress.
    fn quiet(effects: Vec<Effect>) -> Vec<Effect> {
        effects
            .into_iter()
            .filter(|effect| !matches!(effect, Effect::Emit(_, Event::DownloadProgress { .. })))
            .collect()
    }

    fn chunk(id: RequestId, offset: u64, total: u64, bytes: &[u8]) -> BlobChunk {
        BlobChunk {
            stream: id.0,
            offset,
            total: Some(total),
            extension: Some("jpg".into()),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn no_more_than_eight_run_and_the_rest_follow_in_order() {
        let root = tempfile::tempdir().unwrap();
        let media = media(root.path());
        let mut fetches = Fetches::default();
        for index in 0..10 {
            let id = format!("m{index}");
            fetches.park(&account(), &media, media_notice(&id), vec![blob(&id)]);
        }
        // Asked twice, fetched once.
        fetches.park(&account(), &media, media_notice("m0"), vec![blob("m0")]);
        let mut next = 1;
        let started = requests(&fetches.pump(&mut next));
        assert_eq!(started.len(), MAX_FETCHES);
        assert!(fetches.pump(&mut next).is_empty());

        // One ends: the ninth starts, and both events asking for m0 go on.
        let (first, _) = started[0].clone();
        let effects = fetches.chunk(chunk(first, 0, 3, b"abc"));
        let delivered = effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Deliver { failed, .. } if failed.is_empty()))
            .count();
        assert_eq!(delivered, 2);
        assert_eq!(requests(&fetches.pump(&mut next))[0].1, "m8");
        let copy = media.cached(&blob("m0")).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"abc");
        assert_eq!(copy.extension().unwrap(), "jpg");
    }

    #[test]
    fn a_busy_server_is_asked_again_after_a_moment() {
        let root = tempfile::tempdir().unwrap();
        let media = media(root.path());
        let mut fetches = Fetches::default();
        fetches.park(&account(), &media, media_notice("m1"), vec![blob("m1")]);
        let mut next = 1;
        let (first, _) = requests(&fetches.pump(&mut next))[0].clone();
        let effects = fetches
            .reply(first, &ReplyBody::Failed(RequestFailure::Busy))
            .expect("a fetch's answer");
        assert!(effects.is_empty(), "nothing fails yet");
        assert!(fetches.is_waiting());
        assert!(requests(&fetches.pump(&mut next)).is_empty(), "not at once");
        std::thread::sleep(BUSY_RETRY * 2);
        let again = requests(&fetches.pump(&mut next));
        assert_eq!(again.len(), 1);
        assert_ne!(again[0].0, first, "under a new request");
        // An answer to a request that is not a fetch is handed back.
        assert!(
            fetches
                .reply(RequestId(999), &ReplyBody::Cancelled)
                .is_none()
        );
    }

    #[test]
    fn chunks_out_of_order_or_too_large_cancel_and_fail() {
        let root = tempfile::tempdir().unwrap();
        let media = media(root.path());
        let mut fetches = Fetches::default();
        fetches.park(&account(), &media, media_notice("m1"), vec![blob("m1")]);
        let mut next = 1;
        let (id, _) = requests(&fetches.pump(&mut next))[0].clone();
        assert!(quiet(fetches.chunk(chunk(id, 0, 6, b"abc"))).is_empty());
        let effects = quiet(fetches.chunk(chunk(id, 4, 6, b"ef")));
        assert!(
            matches!(effects[0], Effect::Frame(Frame::Cancel(Cancel { id: cancelled })) if cancelled == id)
        );
        assert!(matches!(&effects[1], Effect::Deliver { failed, .. } if failed == &[blob("m1")]));
        assert!(media.cached(&blob("m1")).is_none());

        // An automatic fetch over the limit stops at its first chunk.
        fetches.row(&account(), &media, blob("big"), true);
        let (id, _) = requests(&fetches.pump(&mut next))[0].clone();
        let effects = fetches.chunk(chunk(id, 0, ATTACHMENT_DOWNLOAD_LIMIT + 1, b"x"));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Frame(Frame::Cancel(_))))
        );
        assert!(effects.iter().any(
            |effect| matches!(effect, Effect::Failed(_, failed, Failure::TooLarge) if *failed == blob("big"))
        ));
    }

    #[test]
    fn a_held_file_gone_from_the_server_is_asked_for_again() {
        let root = tempfile::tempdir().unwrap();
        let media = media(root.path());
        let mut fetches = Fetches::default();
        fetches.row(&account(), &media, blob("m1"), false);
        assert!(fetches.is_held(&blob("m1")));
        let mut next = 1;
        assert!(fetches.pump(&mut next).is_empty(), "only when asked");
        fetches.asked(&account(), &media, blob("m1"), true);
        let (id, _) = requests(&fetches.pump(&mut next))[0].clone();
        let effects = fetches
            .reply(id, &ReplyBody::Failed(RequestFailure::BlobGone))
            .unwrap();
        assert!(matches!(
            &effects[..],
            [Effect::Ask(_, Command::Download { manual: true, card: None, message, .. })] if message == "m1"
        ));
        assert!(!fetches.is_held(&blob("m1")));
    }

    #[test]
    fn a_current_copy_is_kept_and_a_lost_connection_starts_again() {
        let root = tempfile::tempdir().unwrap();
        let media = media(root.path());
        let avatar = BlobRef {
            account: account(),
            chat: None,
            id: CHAT.into(),
            kind: BlobKind::Avatar { full: false },
        };
        let slot = media.slot(&avatar, 3, Some("jpg"), 1).unwrap();
        std::fs::write(&slot.staging, b"old").unwrap();
        media.commit(&avatar, &slot).unwrap();
        let mut fetches = Fetches::default();
        fetches.revalidate(&account(), &media, &avatar);
        let mut next = 1;
        let (id, _) = requests(&fetches.pump(&mut next))[0].clone();
        let effects = fetches.chunk(chunk(id, 0, 3, b"new"));
        assert!(matches!(effects[0], Effect::Frame(Frame::Cancel(_))));
        assert_eq!(
            std::fs::read(slot.target).unwrap(),
            b"old",
            "same length, same copy"
        );
        // Checked lately: not again.
        fetches.revalidate(&account(), &media, &avatar);
        assert!(!fetches.is_waiting());

        fetches.park(&account(), &media, media_notice("m1"), vec![blob("m1")]);
        let (id, _) = requests(&fetches.pump(&mut next))[0].clone();
        assert!(quiet(fetches.chunk(chunk(id, 0, 6, b"abc"))).is_empty());
        fetches.lost();
        let (again, _) = requests(&fetches.pump(&mut next))[0].clone();
        assert_ne!(again, id);
        assert!(
            quiet(fetches.chunk(chunk(id, 3, 6, b"def"))).is_empty(),
            "the old stream is dropped"
        );
        let effects = fetches.chunk(chunk(again, 0, 6, b"abcdef"));
        assert!(
            effects.iter().any(
                |effect| matches!(effect, Effect::Deliver { failed, .. } if failed.is_empty())
            )
        );
    }

    #[test]
    fn a_deleted_message_cancels_its_fetch_and_its_event() {
        let root = tempfile::tempdir().unwrap();
        let media = media(root.path());
        let mut fetches = Fetches::default();
        fetches.park(&account(), &media, media_notice("m1"), vec![blob("m1")]);
        fetches.park(&account(), &media, media_notice("m2"), vec![blob("m2")]);
        let mut next = 1;
        let started = requests(&fetches.pump(&mut next));
        let effects = fetches.cancel_where(|blob| blob.id == "m1");
        assert!(
            matches!(&effects[..], [Effect::Frame(Frame::Cancel(Cancel { id }))] if *id == started[0].0)
        );
        assert!(fetches.chunk(chunk(started[0].0, 0, 1, b"x")).is_empty());
        assert_eq!(
            fetches
                .reply(started[0].0, &ReplyBody::Cancelled)
                .map(|effects| effects.len()),
            Some(0)
        );
        let effects = fetches.chunk(chunk(started[1].0, 0, 1, b"y"));
        assert_eq!(
            effects
                .iter()
                .filter(|effect| matches!(effect, Effect::Deliver { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn the_limit_matches_the_servers() {
        #[cfg(feature = "server")]
        assert_eq!(MAX_FETCHES, crate::remote::server::blobs::MAX_FETCHES);
    }
}
