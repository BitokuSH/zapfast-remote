//! The window's read-only questions to an account's archive, answered from
//! the archive alone (remote mode, Phase 5 step 5.5): a page of a chat, the
//! history up to a message, a chat's stars, pins, media, documents and links,
//! search, the starred list, the call log and the statuses.
//!
//! The local worker answers these commands through the functions here, with
//! its own [`Lens`] to finish each message, so its events are what they were.
//! A remote account's replica answers the same commands with the same
//! functions through [`answer`] and [`ArchiveLens`], which finishes messages
//! from what the archive holds, so the window gets the same events whichever
//! side answered. Nothing here touches the WhatsApp engine, the network or a
//! file outside the archive: the module builds without the engine.
//!
//! Which commands are answered here is [`answer`]'s `match`, and the reason
//! for each command that is not is in the classification table
//! (`remote::classify`): a question that needs the engine's protobuf
//! decoding, the server's files or its runtime state is an Action there.
//!
//! Nothing here logs a row, a chat, a message id or a search term.

use std::collections::HashMap;

use crate::archive::Archive;
use crate::backend::{Command, Event, PageKey};
use crate::i18n::Locale;
use crate::model::{
    ChatId, ChatMedia, Content, MEDIA_LIST_LIMIT, MentionRef, Message, PAGE, STATUS_LIFE_SECS,
};
use crate::util::{Words, words};

mod lens;

pub use lens::ArchiveLens;

/// How many starred messages the list shows.
pub const STARRED_LIMIT: usize = 200;
/// How many matches the in-chat search pane shows; one more is read so a
/// full page can be told apart from a truncated one.
pub const CHAT_SEARCH_LIMIT: usize = 80;
/// How many archived messages a search for a quote's target reads.
pub const SEARCH_LIMIT: usize = 50;
/// How many messages history toward a message reads at most.
pub const UNTIL_LIMIT: usize = 2000;

/// What finishes a message read from the archive for the window: ids
/// resolved to the chats they belong to, names and the poll's state.
pub trait Lens {
    fn polish(&self, message: &mut Message);
    /// The language of the texts an answer carries.
    fn locale(&self) -> Locale;
}

/// Who people are, as the archive and its account know them, for finishing
/// quotes, mentions and polls.
pub trait People {
    /// The id a chat or person is filed under: a privacy id with a known
    /// number becomes the number, and our own ids become [`People::own_id`].
    fn canonical_id(&self, id: &str) -> String;
    /// Our own id.
    fn own_id(&self) -> String;
    /// Whether `id` is one of our own.
    fn is_own(&self, id: &str) -> bool;
    /// The name a quote or mention shows for `id`.
    fn name_of(&self, id: &str) -> Option<String>;
    /// The number behind privacy id `user`, if known.
    fn number_of(&self, user: &str) -> Option<&String>;
}

/// The newest page of a chat, or the page before `before`.
pub fn page(archive: &Archive, lens: &dyn Lens, chat: &ChatId, before: Option<&PageKey>) -> Event {
    match archive.messages(
        chat,
        before.map(|(time, id)| (*time, id.as_str())),
        PAGE + 1,
    ) {
        Ok(mut messages) => {
            let complete = messages.len() <= PAGE;
            if !complete {
                messages.remove(0);
            }
            for message in &mut messages {
                lens.polish(message);
            }
            Event::Messages {
                chat: chat.clone(),
                messages,
                older: before.is_some(),
                complete,
            }
        }
        Err(error) => Event::Error(
            words(lens.locale(), Words::CouldNotReadChat).replace("{error}", &error.to_string()),
        ),
    }
}

/// What a chat shows beside its newest page: its starred messages and its
/// pins.
pub fn opened(archive: &Archive, chat: &ChatId) -> Vec<Event> {
    let mut events = Vec::new();
    if let Ok(ids) = archive.starred_ids(chat) {
        events.push(Event::Stars {
            chat: chat.clone(),
            ids: ids.into_iter().collect(),
        });
    }
    events.push(pins(archive, chat));
    events
}

/// One chat's active pins.
pub fn pins(archive: &Archive, chat: &str) -> Event {
    match archive.chat_pins(chat, crate::util::now()) {
        Ok(items) => Event::Pins {
            chat: chat.to_owned(),
            items,
        },
        Err(error) => Event::Error(error.to_string()),
    }
}

/// The history from message `id` up to `before`.
pub fn until(
    archive: &Archive,
    lens: &dyn Lens,
    chat: ChatId,
    id: &str,
    before: &PageKey,
) -> Event {
    let Ok(Some(target)) = archive.message(&chat, id) else {
        return Event::HistoryUnavailable {
            chat,
            error: words(lens.locale(), Words::MessageNotStored),
        };
    };
    match archive.messages_range(&chat, target.timestamp, (before.0, &before.1), UNTIL_LIMIT) {
        Ok(mut messages) => {
            for message in &mut messages {
                lens.polish(message);
            }
            Event::Messages {
                chat,
                messages,
                older: true,
                complete: false,
            }
        }
        // As for a message not stored: the chat stops waiting for older
        // history, and the replied-message jump (G) waiting on this
        // request hears why.
        Err(error) => Event::HistoryUnavailable {
            chat,
            error: words(lens.locale(), Words::CouldNotReadChat)
                .replace("{error}", &error.to_string()),
        },
    }
}

/// A page of the chat's viewer album, centred on `around` when the viewer
/// opened on a message rather than on the newest page.
pub fn chat_media(archive: &Archive, chat: ChatId, around: Option<String>) -> Event {
    let page = match around.as_deref() {
        Some(message) => archive.gallery_around(&chat, message, crate::archive::GALLERY_PAGE),
        None => archive.gallery_media(&chat, crate::archive::GALLERY_PAGE),
    };
    match page {
        Ok(items) => Event::ChatMedia {
            chat,
            around,
            items,
        },
        Err(error) => Event::Error(error.to_string()),
    }
}

/// The info panel's media, documents and links of a chat, or why they
/// could not be listed.
pub fn chat_shared(archive: &Archive, lens: &dyn Lens, chat: ChatId, request: u64) -> Event {
    let result = match archive.media_docs_links(&chat, MEDIA_LIST_LIMIT + 1) {
        Ok(mut rows) => {
            for row in &mut rows {
                lens.polish(row);
            }
            Ok(ChatMedia::collect(chat, rows, MEDIA_LIST_LIMIT))
        }
        Err(error) => {
            log::warn!("could not list a chat's media: {error}");
            Err(error.to_string())
        }
    };
    Event::ChatShared { request, result }
}

/// The in-chat search's matches.
pub fn search_chat(
    archive: &Archive,
    lens: &dyn Lens,
    chat: ChatId,
    query: String,
    from: Option<i64>,
    until: Option<i64>,
) -> Event {
    match archive.search_chat_messages(&chat, &query, from, until, CHAT_SEARCH_LIMIT + 1) {
        Ok(mut messages) => {
            // The extra row is not shown: it is how the pane learns the
            // archive held more, so it can say the list was cut.
            let truncated = messages.len() > CHAT_SEARCH_LIMIT;
            messages.truncate(CHAT_SEARCH_LIMIT);
            for message in &mut messages {
                lens.polish(message);
            }
            Event::ChatHits {
                chat,
                query,
                from,
                until,
                messages,
                truncated,
            }
        }
        Err(error) => Event::Error(
            words(lens.locale(), Words::CouldNotSearch).replace("{error}", &error.to_string()),
        ),
    }
}

/// Archived messages matching a search, to scroll to a quote.
pub fn search(archive: &Archive, lens: &dyn Lens, query: String) -> Event {
    match archive.search_messages(&query, SEARCH_LIMIT) {
        Ok(mut messages) => {
            for message in &mut messages {
                lens.polish(message);
            }
            Event::SearchHits { query, messages }
        }
        Err(error) => Event::Error(
            words(lens.locale(), Words::CouldNotSearch).replace("{error}", &error.to_string()),
        ),
    }
}

/// The starred list.
pub fn starred(archive: &Archive) -> Event {
    match archive.starred(STARRED_LIMIT) {
        Ok(list) => Event::StarredList(list),
        Err(error) => Event::Error(error.to_string()),
    }
}

/// The account's calls, for the Calls page; `None` when the log could not
/// be read.
pub fn call_log(archive: &Archive) -> Option<Event> {
    match archive.call_log(crate::archive::CALL_LOG_LIMIT) {
        Ok(entries) => Some(Event::CallLog(entries)),
        Err(error) => {
            log::warn!("[CALL] the call log could not be read: {error}");
            None
        }
    }
}

/// The statuses still inside their 24 hours at `now`, newest first. The
/// worker forgets older ones before it asks; a replica, which only the
/// server writes, leaves them out.
pub fn statuses(archive: &Archive, now: i64) -> Event {
    let before = now - STATUS_LIFE_SECS;
    let statuses = archive
        .statuses()
        .unwrap_or_default()
        .into_iter()
        .filter(|status| status.timestamp >= before)
        .collect();
    Event::Statuses(statuses)
}

/// What a window needs to draw the account from nothing, as far as the
/// archive holds it: our profile, the contacts, the chat list with its
/// labels, communities and drafts, in the order the worker's
/// `ReplayState` gives them. What only a running worker knows (the link to
/// WhatsApp, a history sync under way, the blocklist, the link preview
/// setting) is not here: a replica opened while its server is out of reach
/// shows the server's state as out of reach instead (step 5.6).
pub fn startup(archive: &Archive, lens: &ArchiveLens) -> Vec<Event> {
    let mut events = Vec::new();
    if let Some(me) = lens.me_event() {
        events.push(me);
    }
    events.push(Event::Contacts(archive.contacts().unwrap_or_default()));
    match archive.chats() {
        Ok(mut chats) => {
            // An empty privacy-id row whose preferences moved to the
            // number's chat stays out, as the worker leaves it out.
            chats.retain(|chat| chat.last.is_some() || lens.canonical_id(&chat.id) == chat.id);
            let ours = lens.ours();
            for chat in &mut chats {
                if let Some(last) = chat.last.as_mut() {
                    last.summary = pn_tokens(lens, &last.summary);
                    last.full = pn_tokens(lens, &last.full);
                }
                chat.labels = archive.chat_labels(&chat.id).unwrap_or_default();
                if chat.is_group() && chat.unread > 0 {
                    chat.unread_mention = archive
                        .unread_mention(&chat.id, chat.unread, &ours)
                        .unwrap_or_default();
                }
            }
            events.push(Event::Chats(chats));
            if let Ok(labels) = archive.labels() {
                events.push(Event::Labels(labels));
            }
            if let Ok(communities) = archive.communities() {
                events.push(Event::Communities(communities));
            }
            events.push(Event::Drafts(archive.drafts().unwrap_or_default()));
        }
        Err(error) => log::warn!("could not list the replica's chats: {error}"),
    }
    events
}

/// Answers a query from an archive only, as the local worker answers it:
/// the same events in the same order. A command this module does not
/// answer comes back, for the caller to send on.
pub fn answer(
    archive: &Archive,
    lens: &dyn Lens,
    command: Command,
) -> Result<Vec<Event>, Box<Command>> {
    Ok(match command {
        Command::LoadChat { chat, before } => {
            let mut events = vec![page(archive, lens, &chat, before.as_ref())];
            if before.is_none() {
                events.extend(opened(archive, &chat));
            }
            events
        }
        Command::LoadUntil { chat, id, before } => vec![until(archive, lens, chat, &id, &before)],
        Command::LoadPins(chat) => vec![pins(archive, &chat)],
        Command::LoadChatMedia { chat, around } => vec![chat_media(archive, chat, around)],
        Command::ListChatShared { chat, request } => {
            vec![chat_shared(archive, lens, chat, request)]
        }
        Command::SearchMessages { query } => vec![search(archive, lens, query)],
        Command::SearchChatMessages {
            chat,
            query,
            from,
            until,
        } => vec![search_chat(archive, lens, chat, query, from, until)],
        Command::LoadStarred => vec![starred(archive)],
        Command::LoadCallLog => call_log(archive).into_iter().collect(),
        Command::LoadStatuses => vec![statuses(archive, crate::util::now())],
        other => return Err(Box::new(other)),
    })
}

/// Finishes a quote and the mentions of a message: ids as their chats are
/// filed, the quoted sender's current name, and numbers for privacy ids in
/// the quoted text.
pub fn polish_people(people: &dyn People, message: &mut Message) {
    if let Some(quoted) = message.quoted.as_mut() {
        if let Some(chat) = quoted.chat.as_mut() {
            *chat = people.canonical_id(chat);
        }
        let sender = people.canonical_id(&quoted.sender);
        // A currently known name replaces a stale label even when the
        // canonical id did not change; an unresolvable one keeps what
        // the archive already has.
        if let Some(name) = people.name_of(&sender) {
            quoted.sender_name = Some(name);
        }
        quoted.sender = sender;
        quoted.summary = pn_tokens(people, &quoted.summary);
        quoted.mentions = quote_mentions(
            people,
            &quoted.summary,
            std::mem::take(&mut quoted.mentions),
        );
    }
    for mention in &mut message.mentions {
        mention.id = people.canonical_id(&mention.id);
    }
}

/// A quote's mentions: the ones it listed, resolved, or those its text's
/// `@user` tokens name.
pub fn quote_mentions(
    people: &dyn People,
    summary: &str,
    listed: Vec<MentionRef>,
) -> Vec<MentionRef> {
    if listed.is_empty() {
        return mention_tokens(people, summary);
    }
    listed
        .into_iter()
        .map(|mention| MentionRef {
            user: people
                .number_of(&mention.user)
                .cloned()
                .unwrap_or(mention.user),
            id: people.canonical_id(&mention.id),
        })
        .collect()
}

/// Replaces known privacy ids in `@user` tokens with phone-number ids.
pub fn pn_tokens(people: &dyn People, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        out.push_str(&rest[..at]);
        out.push('@');
        let after = &rest[at + 1..];
        let digits = after
            .char_indices()
            .find(|(_, c)| !c.is_ascii_digit())
            .map_or(after.len(), |(index, _)| index);
        match people.number_of(&after[..digits]) {
            Some(pn) if digits > 0 => {
                out.push_str(pn);
                rest = &after[digits..];
            }
            _ => rest = after,
        }
    }
    out.push_str(rest);
    out
}

/// Infers canonical mention ids from `@user` tokens.
pub fn mention_tokens(people: &dyn People, text: &str) -> Vec<MentionRef> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        let after = &rest[at + 1..];
        let digits = after
            .char_indices()
            .find(|(_, c)| !c.is_ascii_digit())
            .map_or(after.len(), |(index, _)| index);
        let user = &after[..digits];
        if digits >= 5 {
            let id = match people.number_of(user) {
                Some(pn) => format!("{pn}@s.whatsapp.net"),
                None => format!("{user}@s.whatsapp.net"),
            };
            let id = people.canonical_id(&id);
            if !found.iter().any(|known: &MentionRef| known.user == user) {
                found.push(MentionRef {
                    user: user.to_owned(),
                    id,
                });
            }
        }
        rest = after;
    }
    found
}

/// Counts a poll's latest votes into its state: the counts per option, our
/// own selection, how many voted, and, with `voters`, who voted what.
pub fn count_votes(archive: &Archive, people: &dyn People, row: &mut Message, voters: bool) {
    let (chat, id) = (row.chat.clone(), row.id.clone());
    let Content::Poll { options, state, .. } = &mut row.content else {
        return;
    };
    state.counts = vec![0; options.len()];
    state.selected.clear();
    state.voters = 0;
    state.votes.clear();
    let mut latest = HashMap::new();
    for vote in archive.poll_votes(&chat, &id).unwrap_or_default() {
        let voter = if vote.from_me {
            people.own_id()
        } else {
            people.canonical_id(&vote.voter)
        };
        latest.insert(voter, vote);
    }
    for (voter, vote) in latest {
        let Some(choices) = vote.choices else {
            continue;
        };
        if vote.from_me || people.is_own(&vote.voter) {
            state.selected = choices.clone();
        }
        if !choices.is_empty() {
            state.voters += 1;
            if voters {
                state.votes.push(crate::model::PollVoter {
                    name: if vote.from_me || people.is_own(&vote.voter) {
                        "You".into()
                    } else {
                        people.name_of(&voter).unwrap_or_else(|| {
                            crate::util::phone(voter.split('@').next().unwrap_or(&voter))
                        })
                    },
                    id: voter,
                    from_me: vote.from_me || people.is_own(&vote.voter),
                    timestamp: vote.at / 1000,
                    choices: choices.clone(),
                });
            }
        }
        for index in choices {
            if let Some(count) = state.counts.get_mut(index) {
                *count += 1;
            }
        }
    }
    state
        .votes
        .sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| a.id.cmp(&b.id)));
}
