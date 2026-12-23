//! Which connection a reply-class event answers (ADR-014).
//!
//! The worker's events carry no request id: a `PollVoted` names its chat and
//! message, a `GroupCreated` the number its command carried. So each request
//! that expects a reply leaves an entry keyed by what its reply will repeat,
//! and the reply goes to the oldest entry with the same key.
//!
//! - Numbers a client chose (`CreateGroup`'s and `NewContact`'s `request`,
//!   `ListChatShared`'s, a status post's `attempt`) are replaced by numbers
//!   of the hub's own before the worker sees them, so two clients counting
//!   from one cannot collide, and put back in the reply.
//! - Otherwise the key is the fields the reply repeats (chat, message,
//!   query, privacy kind, invite code). A refused send is matched by its
//!   chat and what it carried, else by its chat alone.
//! - An upload's progress names a number the worker chose: its first report
//!   is matched by chat to a `SendFiles` or `SendImage`, one per file, and
//!   later reports and its end follow that number.
//! - `Receipts` is not routed here: the hub sends it to the connections
//!   following its message ([`receipts`](super::receipts)).
//!
//! What matches nothing: `Info` and `Error` go to every connection of the
//! account as `Unrequested` (an archive or sync failure has no request); a
//! reply carrying a secret (an invite link or code), a number of the hub's
//! own or an account's state replay is dropped; any other goes to every
//! connection as `Unrequested`.
//!
//! Entries a reply never came for are dropped after [`PENDING_LIFETIME`],
//! the oldest first past [`MAX_PENDING`] per account, and with their
//! connection. Nothing here is logged: keys hold chat ids and texts.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use sha2::Digest;

use super::ConnectionId;
use crate::remote::wire::{
    Action, QueryBody, RemoteAccountId, ReplyBody, RequestBody, RequestId, Unsent,
};

/// How long a request waits for its reply before it is forgotten.
pub const PENDING_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// How many requests of one account wait for replies at most.
pub const MAX_PENDING: usize = 1024;

/// Separates the fields of a key.
const SEP: char = '\u{1f}';

/// The connection and request a reply goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    pub connection: ConnectionId,
    pub request: RequestId,
}

/// Where a reply-class event goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Routed {
    /// To the connection that asked, as the answer to its request.
    To(Route),
    /// To every connection of the account, as `Unrequested`.
    Everyone,
    /// Nowhere.
    Dropped,
}

/// Which kind of reply a key is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Family {
    Stars,
    ChatHits,
    SearchHits,
    ChatShared,
    ChatMedia,
    History,
    ForwardLimit,
    State,
    Interactive,
    PollCreated,
    PollVoted,
    Communities,
    Subgroup,
    StickerPack,
    Upload,
    Privacy,
    InvitePreview,
    InviteJoined,
    InviteLink,
    MembersAdded,
    Permission,
    MemberChanged,
    GroupCreated,
    Contact,
    Status,
    Refused,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Key {
    /// A number of the hub's own, in place of the client's.
    Tag(Family, u64),
    /// The fields the reply repeats, joined by [`SEP`].
    Fields(Family, String),
}

struct Pending {
    route: Route,
    key: Key,
    /// The client's own number a tag replaced.
    original: Option<u64>,
    /// Uploads still to be matched to this send.
    uploads: usize,
    made: Instant,
}

/// The requests of every account waiting for their replies.
#[derive(Default)]
pub struct Routes {
    pending: HashMap<RemoteAccountId, VecDeque<Pending>>,
    /// Uploads already matched, by the worker's number.
    uploads: HashMap<(RemoteAccountId, u64), Route>,
    next_tag: u64,
}

fn join(fields: &[&str]) -> String {
    let mut out = String::new();
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            out.push(SEP);
        }
        out.push_str(field);
    }
    out
}

/// The longest field a key holds as it is.
const LONG: usize = 128;

/// `field` as keys hold it. A long one, such as a message's text, is its
/// digest: requests waiting for replies then take little room, and keep no
/// copy of what was sent.
fn short(field: &str) -> String {
    if field.len() <= LONG {
        return field.to_owned();
    }
    crate::settings::hex(&sha2::Sha256::digest(field.as_bytes()))
}

fn fields(family: Family, values: &[&str]) -> Key {
    let values: Vec<String> = values.iter().map(|value| short(value)).collect();
    let values: Vec<&str> = values.iter().map(String::as_str).collect();
    let joined = join(&values);
    // A refused send is also looked for by its chat alone.
    if family == Family::Refused {
        return Key::Fields(family, joined);
    }
    Key::Fields(family, short(&joined))
}

fn optional<T: ToString>(value: &Option<T>) -> String {
    value.as_ref().map_or_else(String::new, ToString::to_string)
}

/// What a refused send carried, as a send's action and its `Unsent` both
/// describe it.
fn refused(chat: &str, carried: &str) -> Key {
    fields(Family::Refused, &[chat, carried])
}

fn location(latitude: f64, longitude: f64) -> String {
    format!("location{SEP}{latitude}{SEP}{longitude}")
}

fn files(count: usize, caption: &Option<String>) -> String {
    format!("files{SEP}{count}{SEP}{}", optional(caption))
}

fn image(width: u32, height: u32, caption: &Option<String>) -> String {
    format!("image{SEP}{width}{SEP}{height}{SEP}{}", optional(caption))
}

fn unsent(unsent: &Unsent) -> String {
    match unsent {
        Unsent::Text(text) => format!("text{SEP}{text}"),
        Unsent::Location {
            latitude,
            longitude,
        } => location(*latitude, *longitude),
        Unsent::Voice(samples) => format!("voice{SEP}{}", samples.len()),
        Unsent::Files {
            uploads, caption, ..
        } => files(uploads.len(), caption),
        Unsent::Image {
            width,
            height,
            caption,
            ..
        } => image(*width, *height, caption),
        Unsent::Sticker => "sticker".into(),
        Unsent::Gif => "gif".into(),
    }
}

impl Routes {
    fn tag(&mut self) -> u64 {
        self.next_tag += 1;
        self.next_tag
    }

    /// Records what `body`, sent on `route` for `account`, expects in reply,
    /// replacing the numbers a client chose with the hub's own.
    pub fn expect(
        &mut self,
        account: &RemoteAccountId,
        route: Route,
        body: &mut RequestBody,
        now: Instant,
    ) {
        let mut keys: Vec<(Key, Option<u64>, usize)> = Vec::new();
        match body {
            RequestBody::Query(query) => match query {
                QueryBody::LoadChat { chat, .. } => {
                    keys.push((fields(Family::Stars, &[chat]), None, 0));
                }
                QueryBody::LoadUntil { chat, .. } => {
                    keys.push((fields(Family::History, &[chat]), None, 0));
                }
                QueryBody::LoadChatMedia { chat, around } => {
                    let around = optional(around);
                    keys.push((fields(Family::ChatMedia, &[chat, &around]), None, 0));
                }
                QueryBody::ListChatShared { request, .. } => {
                    let tag = self.tag();
                    keys.push((Key::Tag(Family::ChatShared, tag), Some(*request), 0));
                    *request = tag;
                }
                QueryBody::SearchMessages { query } => {
                    keys.push((fields(Family::SearchHits, &[query]), None, 0));
                }
                QueryBody::SearchChatMessages {
                    chat,
                    query,
                    from,
                    until,
                } => {
                    let (from, until) = (optional(from), optional(until));
                    keys.push((
                        fields(Family::ChatHits, &[chat, query, &from, &until]),
                        None,
                        0,
                    ));
                }
                _ => {}
            },
            RequestBody::Action(action) => match action {
                Action::ForwardLimit {
                    from_chat,
                    messages,
                } => {
                    let mut values = vec![from_chat.as_str()];
                    values.extend(messages.iter().map(String::as_str));
                    keys.push((fields(Family::ForwardLimit, &values), None, 0));
                }
                Action::ReplayState => {
                    keys.push((fields(Family::State, &[]), None, 0));
                }
                Action::SendText { chat, text, .. } => {
                    keys.push((refused(chat, &format!("text{SEP}{text}")), None, 0));
                }
                Action::SendLocation {
                    chat,
                    latitude,
                    longitude,
                    ..
                } => {
                    keys.push((refused(chat, &location(*latitude, *longitude)), None, 0));
                }
                Action::SendVoice {
                    chat,
                    samples,
                    upload,
                    ..
                } => {
                    let length = upload.map_or(samples.len() as u64, |voice| voice.samples);
                    let carried = format!("voice{SEP}{length}");
                    keys.push((refused(chat, &carried), None, 0));
                }
                Action::SendFiles {
                    chat,
                    uploads,
                    caption,
                    ..
                } => {
                    keys.push((fields(Family::Upload, &[chat]), None, uploads.len()));
                    keys.push((refused(chat, &files(uploads.len(), caption)), None, 0));
                }
                Action::SendImage {
                    chat,
                    width,
                    height,
                    caption,
                    ..
                } => {
                    keys.push((fields(Family::Upload, &[chat]), None, 1));
                    keys.push((refused(chat, &image(*width, *height, caption)), None, 0));
                }
                Action::SendSticker { chat, .. } => {
                    keys.push((refused(chat, "sticker"), None, 0));
                }
                Action::SendGif { chat, .. } => {
                    keys.push((refused(chat, "gif"), None, 0));
                }
                Action::ReplyInteractive { chat, message, .. } => {
                    keys.push((fields(Family::Interactive, &[chat, message]), None, 0));
                }
                Action::CreatePoll { chat, .. } => {
                    keys.push((fields(Family::PollCreated, &[chat]), None, 0));
                }
                Action::VotePoll { chat, message, .. } => {
                    keys.push((fields(Family::PollVoted, &[chat, message]), None, 0));
                }
                Action::RefreshCommunities => {
                    keys.push((fields(Family::Communities, &[]), None, 0));
                }
                Action::JoinCommunitySubgroup {
                    community,
                    subgroup,
                } => {
                    keys.push((fields(Family::Subgroup, &[community, subgroup]), None, 0));
                }
                Action::ViewStickerPack { .. } => {
                    keys.push((fields(Family::StickerPack, &[]), None, 0));
                }
                Action::SetAccountPrivacy { kind, .. } => {
                    let kind = format!("{kind:?}");
                    keys.push((fields(Family::Privacy, &[&kind]), None, 0));
                }
                Action::PreviewInvite(code) => {
                    keys.push((fields(Family::InvitePreview, &[code.expose()]), None, 0));
                }
                Action::JoinInvite(code) => {
                    keys.push((fields(Family::InviteJoined, &[code.expose()]), None, 0));
                }
                Action::GroupInviteLink { chat, reset } => {
                    let reset = reset.to_string();
                    keys.push((fields(Family::InviteLink, &[chat, &reset]), None, 0));
                }
                Action::AddGroupMembers { chat, .. } => {
                    keys.push((fields(Family::MembersAdded, &[chat]), None, 0));
                }
                Action::SetGroupPermission {
                    chat, permission, ..
                } => {
                    let permission = format!("{permission:?}");
                    keys.push((fields(Family::Permission, &[chat, &permission]), None, 0));
                }
                Action::ChangeGroupMember {
                    chat,
                    member,
                    change,
                } => {
                    let change = format!("{change:?}");
                    keys.push((
                        fields(Family::MemberChanged, &[chat, member, &change]),
                        None,
                        0,
                    ));
                }
                Action::CreateGroup { request, .. } => {
                    let tag = self.tag();
                    keys.push((Key::Tag(Family::GroupCreated, tag), Some(*request), 0));
                    *request = tag;
                }
                Action::NewContact { request, .. } => {
                    let tag = self.tag();
                    keys.push((Key::Tag(Family::Contact, tag), Some(*request), 0));
                    *request = tag;
                }
                Action::SendStatusText { attempt, .. }
                | Action::SendStatusImage { attempt, .. } => {
                    let tag = self.tag();
                    keys.push((Key::Tag(Family::Status, tag), Some(*attempt), 0));
                    *attempt = tag;
                }
                _ => {}
            },
            // The hub answers these itself, by request id.
            RequestBody::Blob(_) | RequestBody::Replica(_) | RequestBody::Rejoin(_) => {}
        }
        if keys.is_empty() {
            return;
        }
        let waiting = self.pending.entry(account.clone()).or_default();
        waiting.retain(|pending| now.duration_since(pending.made) < PENDING_LIFETIME);
        for (key, original, uploads) in keys {
            waiting.push_back(Pending {
                route,
                key,
                original,
                uploads,
                made: now,
            });
        }
        while waiting.len() > MAX_PENDING {
            waiting.pop_front();
        }
    }

    /// Takes the oldest entry of `account` that `matches`, leaving it in
    /// place unless `done`.
    fn take(
        &mut self,
        account: &RemoteAccountId,
        matches: impl Fn(&Key) -> bool,
        done: bool,
    ) -> Option<(Route, Option<u64>)> {
        let waiting = self.pending.get_mut(account)?;
        let index = waiting.iter().position(|pending| matches(&pending.key))?;
        let found = (waiting[index].route, waiting[index].original);
        if done {
            waiting.remove(index);
        }
        Some(found)
    }

    fn by_key(&mut self, account: &RemoteAccountId, key: &Key, done: bool) -> Routed {
        match self.take(account, |pending| pending == key, done) {
            Some((route, _)) => Routed::To(route),
            None => Routed::Everyone,
        }
    }

    /// Puts back the client's number in place of the hub's `tag`.
    fn by_tag(
        &mut self,
        account: &RemoteAccountId,
        family: Family,
        tag: &mut u64,
        done: bool,
    ) -> Routed {
        let key = Key::Tag(family, *tag);
        match self.take(account, |pending| *pending == key, done) {
            Some((route, original)) => {
                if let Some(original) = original {
                    *tag = original;
                }
                Routed::To(route)
            }
            // The hub's own number means nothing to a client.
            None => Routed::Dropped,
        }
    }

    /// Finds the connection `body`, emitted by `account`'s worker, answers.
    /// Puts back the numbers [`Routes::expect`] replaced.
    pub fn route(&mut self, account: &RemoteAccountId, body: &mut ReplyBody) -> Routed {
        match body {
            // The hub's own answers; the worker never emits them.
            ReplyBody::Accounts { .. }
            | ReplyBody::AccountAdded { .. }
            | ReplyBody::Cancelled
            | ReplyBody::Rejoined
            | ReplyBody::Failed(_)
            | ReplyBody::UploadReady { .. }
            | ReplyBody::Uploaded { .. }
            | ReplyBody::Changes(_)
            | ReplyBody::SnapshotReady(_) => Routed::Dropped,
            ReplyBody::Stars { chat, .. } => {
                self.by_key(account, &fields(Family::Stars, &[chat]), true)
            }
            ReplyBody::ChatHits {
                chat,
                query,
                from,
                until,
                ..
            } => {
                let (from, until) = (optional(from), optional(until));
                let key = fields(Family::ChatHits, &[chat, query, &from, &until]);
                self.by_key(account, &key, true)
            }
            ReplyBody::SearchHits { query, .. } => {
                self.by_key(account, &fields(Family::SearchHits, &[query]), true)
            }
            ReplyBody::ChatShared { request, .. } => {
                self.by_tag(account, Family::ChatShared, request, true)
            }
            ReplyBody::ChatMedia { chat, around, .. } => {
                let around = optional(around);
                self.by_key(account, &fields(Family::ChatMedia, &[chat, &around]), true)
            }
            ReplyBody::HistoryUnavailable { chat, .. } => {
                self.by_key(account, &fields(Family::History, &[chat]), true)
            }
            ReplyBody::ForwardLimit {
                from_chat,
                messages,
                ..
            } => {
                let mut values = vec![from_chat.as_str()];
                values.extend(messages.iter().map(String::as_str));
                self.by_key(account, &fields(Family::ForwardLimit, &values), true)
            }
            // The hub sends receipts to their message's followers itself.
            ReplyBody::Receipts(_) => Routed::Dropped,
            // The others have the state already: never to all.
            ReplyBody::StateReplay(_) => {
                secret(self.by_key(account, &fields(Family::State, &[]), true))
            }
            ReplyBody::InteractiveReplyState {
                chat,
                message,
                pending,
            } => {
                let key = fields(Family::Interactive, &[chat, message]);
                self.by_key(account, &key, !*pending)
            }
            ReplyBody::PollCreated { chat, .. } => {
                self.by_key(account, &fields(Family::PollCreated, &[chat]), true)
            }
            ReplyBody::PollVoted { chat, message, .. } => {
                let key = fields(Family::PollVoted, &[chat, message]);
                self.by_key(account, &key, true)
            }
            ReplyBody::CommunitiesRefreshFailed(_) => {
                self.by_key(account, &fields(Family::Communities, &[]), true)
            }
            ReplyBody::SubgroupJoined {
                community,
                subgroup,
                ..
            } => {
                let key = fields(Family::Subgroup, &[community, subgroup]);
                self.by_key(account, &key, true)
            }
            ReplyBody::StickerPackPreview(_) => {
                self.by_key(account, &fields(Family::StickerPack, &[]), true)
            }
            ReplyBody::UploadProgress { id, chat, .. } => {
                if let Some(route) = self.uploads.get(&(account.clone(), *id)) {
                    return Routed::To(*route);
                }
                let key = fields(Family::Upload, &[chat]);
                let Some(waiting) = self.pending.get_mut(account) else {
                    return Routed::Dropped;
                };
                let Some(index) = waiting.iter().position(|pending| pending.key == key) else {
                    // Another client's upload strip has nothing to show.
                    return Routed::Dropped;
                };
                let route = waiting[index].route;
                waiting[index].uploads = waiting[index].uploads.saturating_sub(1);
                if waiting[index].uploads == 0 {
                    waiting.remove(index);
                }
                self.uploads.insert((account.clone(), *id), route);
                Routed::To(route)
            }
            ReplyBody::UploadEnded { id } => match self.uploads.remove(&(account.clone(), *id)) {
                Some(route) => Routed::To(route),
                None => Routed::Dropped,
            },
            ReplyBody::AccountPrivacySaved { kind } | ReplyBody::AccountPrivacyFailed { kind } => {
                let kind = format!("{kind:?}");
                self.by_key(account, &fields(Family::Privacy, &[&kind]), true)
            }
            // Secrets: never to a connection that did not ask.
            ReplyBody::InvitePreview { code, .. } => secret(self.by_key(
                account,
                &fields(Family::InvitePreview, &[code.expose()]),
                true,
            )),
            ReplyBody::InviteJoined { code, .. } => secret(self.by_key(
                account,
                &fields(Family::InviteJoined, &[code.expose()]),
                true,
            )),
            ReplyBody::GroupInviteLink { chat, reset, .. } => {
                let reset = reset.to_string();
                let key = fields(Family::InviteLink, &[chat, &reset]);
                secret(self.by_key(account, &key, true))
            }
            ReplyBody::GroupMembersAdded { chat, .. } => {
                self.by_key(account, &fields(Family::MembersAdded, &[chat]), true)
            }
            ReplyBody::GroupPermissionSaved {
                chat, permission, ..
            } => {
                let permission = format!("{permission:?}");
                let key = fields(Family::Permission, &[chat, &permission]);
                self.by_key(account, &key, true)
            }
            ReplyBody::GroupMemberChanged {
                chat,
                member,
                change,
                ..
            } => {
                let change = format!("{change:?}");
                let key = fields(Family::MemberChanged, &[chat, member, &change]);
                self.by_key(account, &key, true)
            }
            ReplyBody::GroupCreated { request, .. } => {
                self.by_tag(account, Family::GroupCreated, request, true)
            }
            ReplyBody::ContactFailed { request, .. } | ReplyBody::ContactReady { request, .. } => {
                self.by_tag(account, Family::Contact, request, true)
            }
            ReplyBody::StatusPosted { attempt } | ReplyBody::StatusFailed { attempt, .. } => {
                self.by_tag(account, Family::Status, attempt, true)
            }
            ReplyBody::SendRefused {
                chat,
                unsent: carried,
                ..
            } => {
                let exact = refused(chat, &unsent(carried));
                if let Some((route, _)) = self.take(account, |pending| *pending == exact, true) {
                    return Routed::To(route);
                }
                // The worker may hand back what it carried changed (a
                // mention rewritten): any send to the chat, oldest first.
                let prefix = format!("{}{SEP}", short(chat));
                match self.take(
                    account,
                    |pending| {
                        matches!(pending, Key::Fields(Family::Refused, fields)
                            if fields.starts_with(&prefix))
                    },
                    true,
                ) {
                    Some((route, _)) => Routed::To(route),
                    None => Routed::Everyone,
                }
            }
            ReplyBody::Info(_) | ReplyBody::Error(_) => Routed::Everyone,
        }
    }

    /// Forgets a request that never reached the worker.
    pub fn forget_request(&mut self, account: &RemoteAccountId, route: Route) {
        if let Some(waiting) = self.pending.get_mut(account) {
            waiting.retain(|pending| pending.route != route);
        }
    }

    /// Forgets every request of a connection that went away.
    pub fn forget_connection(&mut self, connection: ConnectionId) {
        for waiting in self.pending.values_mut() {
            waiting.retain(|pending| pending.route.connection != connection);
        }
        self.uploads
            .retain(|_, route| route.connection != connection);
    }

    /// Forgets every request of an account being removed.
    pub fn forget_account(&mut self, account: &RemoteAccountId) {
        self.pending.remove(account);
        self.uploads.retain(|(owner, _), _| owner != account);
    }

    /// How many requests wait for replies, for tests and counts in logs.
    pub fn waiting(&self) -> usize {
        self.pending.values().map(VecDeque::len).sum()
    }
}

/// A secret reply that matched no request is dropped, never sent to all.
fn secret(routed: Routed) -> Routed {
    match routed {
        Routed::Everyone => Routed::Dropped,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Refusal;
    use crate::remote::wire::{Secret, UploadId};

    fn account() -> RemoteAccountId {
        RemoteAccountId("1".into())
    }

    fn route(connection: u64, request: u64) -> Route {
        Route {
            connection: ConnectionId(connection),
            request: RequestId(request),
        }
    }

    fn send_text(chat: &str, text: &str) -> RequestBody {
        RequestBody::Action(Action::SendText {
            chat: chat.into(),
            text: text.into(),
            quoting: None,
            mentions: Vec::new(),
            preview: None,
        })
    }

    fn refused_text(chat: &str, text: &str) -> ReplyBody {
        ReplyBody::SendRefused {
            chat: chat.into(),
            quoting: None,
            unsent: Unsent::Text(text.into()),
            reason: Refusal::Offline,
        }
    }

    #[test]
    fn a_refused_send_returns_to_its_sender() {
        let mut routes = Routes::default();
        let now = Instant::now();
        routes.expect(&account(), route(1, 1), &mut send_text("c", "first"), now);
        routes.expect(&account(), route(2, 1), &mut send_text("c", "second"), now);
        let mut reply = refused_text("c", "second");
        assert_eq!(
            routes.route(&account(), &mut reply),
            Routed::To(route(2, 1))
        );
        // Changed on the way back: the oldest send to the chat.
        let mut reply = refused_text("c", "first, rewritten");
        assert_eq!(
            routes.route(&account(), &mut reply),
            Routed::To(route(1, 1))
        );
        let mut reply = refused_text("c", "first");
        assert_eq!(routes.route(&account(), &mut reply), Routed::Everyone);
        assert_eq!(routes.waiting(), 0);
    }

    #[test]
    fn a_long_text_waits_as_its_digest_and_still_finds_its_sender() {
        let mut routes = Routes::default();
        let now = Instant::now();
        let long = "fixture ".repeat(10_000);
        routes.expect(&account(), route(1, 1), &mut send_text("c", &long), now);
        let kept = &routes.pending[&account()][0].key;
        assert!(matches!(kept, Key::Fields(_, fields) if fields.len() < 100));
        assert_eq!(
            routes.route(&account(), &mut refused_text("c", &long)),
            Routed::To(route(1, 1))
        );
        // A chat of any length is found by itself too.
        let chat = "c".repeat(10_000);
        routes.expect(&account(), route(2, 1), &mut send_text(&chat, "one"), now);
        assert_eq!(
            routes.route(&account(), &mut refused_text(&chat, "rewritten")),
            Routed::To(route(2, 1))
        );
    }

    #[test]
    fn an_upload_follows_the_number_its_first_report_names() {
        let mut routes = Routes::default();
        let mut send = RequestBody::Action(Action::SendFiles {
            chat: "c".into(),
            uploads: vec![UploadId(1), UploadId(2)],
            documents: false,
            view_once: false,
            caption: None,
            mentions: Vec::new(),
            quoting: None,
        });
        routes.expect(&account(), route(3, 4), &mut send, Instant::now());
        let progress = |id| ReplyBody::UploadProgress {
            id,
            chat: "c".into(),
            name: "fixture.jpg".into(),
            percent: 0,
            seconds_left: None,
        };
        for id in [10, 11, 10, 11] {
            assert_eq!(
                routes.route(&account(), &mut progress(id)),
                Routed::To(route(3, 4))
            );
        }
        // Both files matched: a third upload to the chat is someone else's.
        assert_eq!(routes.route(&account(), &mut progress(12)), Routed::Dropped);
        let mut ended = ReplyBody::UploadEnded { id: 10 };
        assert_eq!(
            routes.route(&account(), &mut ended),
            Routed::To(route(3, 4))
        );
        assert_eq!(routes.route(&account(), &mut ended), Routed::Dropped);
        routes.forget_connection(ConnectionId(3));
        let mut ended = ReplyBody::UploadEnded { id: 11 };
        assert_eq!(routes.route(&account(), &mut ended), Routed::Dropped);
    }

    #[test]
    fn a_secret_nobody_asked_for_is_dropped() {
        let mut routes = Routes::default();
        let mut preview = ReplyBody::InvitePreview {
            code: Secret::new("fixture-code"),
            result: Err("gone".into()),
        };
        assert_eq!(routes.route(&account(), &mut preview), Routed::Dropped);
        routes.expect(
            &account(),
            route(1, 2),
            &mut RequestBody::Action(Action::PreviewInvite(Secret::new("fixture-code"))),
            Instant::now(),
        );
        assert_eq!(
            routes.route(&account(), &mut preview),
            Routed::To(route(1, 2))
        );
    }

    #[test]
    fn receipts_leave_nothing_waiting_and_are_not_routed_here() {
        let mut routes = Routes::default();
        let mut watch = RequestBody::Action(Action::WatchReceipts(Some(("c".into(), "m".into()))));
        routes.expect(&account(), route(1, 1), &mut watch, Instant::now());
        assert_eq!(routes.waiting(), 0);
        let mut receipts = ReplyBody::Receipts(Default::default());
        assert_eq!(routes.route(&account(), &mut receipts), Routed::Dropped);
    }

    #[test]
    fn requests_waiting_too_long_are_forgotten() {
        let mut routes = Routes::default();
        let start = Instant::now();
        let poll = |message: &str| {
            RequestBody::Action(Action::VotePoll {
                chat: "c".into(),
                message: message.into(),
                choices: vec![1],
            })
        };
        routes.expect(&account(), route(1, 1), &mut poll("old"), start);
        routes.expect(
            &account(),
            route(1, 2),
            &mut poll("new"),
            start + PENDING_LIFETIME,
        );
        assert_eq!(routes.waiting(), 1);
        for index in 0..MAX_PENDING + 5 {
            routes.expect(
                &account(),
                route(1, 3 + index as u64),
                &mut poll("many"),
                start + PENDING_LIFETIME,
            );
        }
        assert_eq!(routes.waiting(), MAX_PENDING);
    }
}
