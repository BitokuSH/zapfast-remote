//! Finishing messages from the archive alone, for a replica's answers.
//!
//! The local worker finishes a message with what it holds in memory and
//! with the engine: it parses ids with the protocol's own types, reads a
//! poll's definition from its protobuf and knows which polls it is asking
//! the phone about. A replica has only the archive, which the worker keeps
//! up to date with the same names, numbers and votes, so [`ArchiveLens`]
//! reads them from there and gives the same result for every field the
//! window receives over the wire. What the wire never carries it leaves
//! out as the wire does: a poll's voters by name (and with them whether a
//! poll hides them, which only the protobuf says). A poll's recovery from
//! the phone is the server's to run: a poll whose votes are not complete
//! asks for it (`refresh_needed`), the window then sends `RefreshPoll`, and
//! the server's answer replaces the row.

use std::collections::HashMap;

use super::{Lens, People, count_votes, polish_people};
use crate::archive::Archive;
use crate::i18n::Locale;
use crate::model::{Contact, Content, Message};

/// A replica's view of the account's people, read once from the archive.
pub struct ArchiveLens<'a> {
    archive: &'a Archive,
    locale: Locale,
    me_pn: Option<String>,
    me_lid: Option<String>,
    lid_to_pn: HashMap<String, String>,
    contacts: HashMap<String, Contact>,
}

impl<'a> ArchiveLens<'a> {
    /// Reads our ids, the privacy ids' numbers and the contacts from
    /// `archive`, as the worker loads them when it starts.
    pub fn load(archive: &'a Archive, locale: Locale) -> Self {
        Self {
            archive,
            locale,
            me_pn: archive.meta("me_pn").ok().flatten(),
            me_lid: archive.meta("me_lid").ok().flatten(),
            lid_to_pn: archive.lids().unwrap_or_default().into_iter().collect(),
            contacts: archive
                .contacts()
                .unwrap_or_default()
                .into_iter()
                .map(|contact| (contact.id.clone(), contact))
                .collect(),
        }
    }

    fn polish_poll(&self, row: &mut Message) {
        let (chat, id) = (row.chat.clone(), row.id.clone());
        let Content::Poll { options, state, .. } = &mut row.content else {
            return;
        };
        // How many options may be chosen is stored with the poll; the
        // protobuf only fills it in for polls filed before it was.
        state.selectable = if state.selectable == 0 {
            options.len()
        } else {
            state.selectable.min(options.len())
        };
        state.hide_voter_names = false;
        state.can_vote = self.archive.poll_key(&chat, &id).ok().flatten().is_some();
        state.history_complete = self.archive.has_poll_history(&chat, &id).unwrap_or(false);
        state.refreshing = false;
        state.refresh_failed = false;
        state.refresh_needed = !state.history_complete;
        count_votes(self.archive, self, row, false);
    }
}

impl Lens for ArchiveLens<'_> {
    fn polish(&self, message: &mut Message) {
        self.polish_poll(message);
        polish_people(self, message);
    }

    fn locale(&self) -> Locale {
        self.locale
    }
}

impl ArchiveLens<'_> {
    /// Our profile as the worker announces it (`Event::Me`), once the
    /// archive knows who we are.
    pub fn me_event(&self) -> Option<crate::backend::Event> {
        if self.me_pn.is_none() && self.me_lid.is_none() {
            return None;
        }
        Some(crate::backend::Event::Me {
            id: self.me(),
            lid: self.me_lid.clone(),
            name: self.archive.meta("me_name").ok().flatten(),
            // An empty value records that the account has no About text.
            about: self
                .archive
                .meta("me_about")
                .ok()
                .flatten()
                .filter(|about| !about.is_empty()),
        })
    }

    /// Our own ids, as a group's unread mention looks for them.
    pub fn ours(&self) -> Vec<&str> {
        [self.me_pn.as_deref(), self.me_lid.as_deref()]
            .into_iter()
            .flatten()
            .collect()
    }

    fn me(&self) -> String {
        self.me_pn
            .clone()
            .or_else(|| self.me_lid.clone())
            .unwrap_or_else(|| "me".to_owned())
    }

    fn is_me(&self, id: &str) -> bool {
        self.me_pn.as_deref() == Some(id) || self.me_lid.as_deref() == Some(id)
    }
}

impl People for ArchiveLens<'_> {
    fn canonical_id(&self, id: &str) -> String {
        let Some((user, server)) = id.split_once('@') else {
            return id.to_owned();
        };
        // Filed ids carry no device; a privacy id's own may.
        let user = user.split_once(':').map_or(user, |(base, _)| base);
        if server == "lid"
            && let Some(pn) = self.lid_to_pn.get(user)
        {
            let pn = format!("{pn}@s.whatsapp.net");
            return if self.is_me(&pn) { self.me() } else { pn };
        }
        let id = format!("{user}@{server}");
        if self.is_me(&id) {
            return self.me();
        }
        id
    }

    fn own_id(&self) -> String {
        self.me()
    }

    fn is_own(&self, id: &str) -> bool {
        self.is_me(id)
    }

    fn name_of(&self, id: &str) -> Option<String> {
        if self.is_me(id) || id == self.me() {
            return Some("You".to_owned());
        }
        if let Some(name) = self.contacts.get(id).and_then(Contact::label) {
            return Some(name);
        }
        crate::model::phone_of(id).map(crate::util::phone)
    }

    fn number_of(&self, user: &str) -> Option<&String> {
        self.lid_to_pn.get(user)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_resolve_as_the_worker_files_them() {
        let archive = Archive::in_memory().unwrap();
        archive
            .set_meta("me_pn", "15550000000@s.whatsapp.net")
            .unwrap();
        archive.set_meta("me_lid", "90000000000001@lid").unwrap();
        archive.put_lid("90000000000002", "15550000002").unwrap();
        archive.put_lid("90000000000001", "15550000000").unwrap();
        let lens = ArchiveLens::load(&archive, Locale::default());
        let me = "15550000000@s.whatsapp.net";
        assert_eq!(
            lens.canonical_id("90000000000002@lid"),
            "15550000002@s.whatsapp.net"
        );
        assert_eq!(
            lens.canonical_id("90000000000002:3@lid"),
            "15550000002@s.whatsapp.net"
        );
        assert_eq!(lens.canonical_id("90000000000001@lid"), me);
        assert_eq!(
            lens.canonical_id("90000000000009@lid"),
            "90000000000009@lid"
        );
        assert_eq!(
            lens.canonical_id("120363000000000001@g.us"),
            "120363000000000001@g.us"
        );
        assert_eq!(lens.canonical_id("mention-all"), "mention-all");
        assert_eq!(lens.name_of(me).as_deref(), Some("You"));
        assert_eq!(
            pn_tokens_of(&lens, "hi @90000000000002 and @123"),
            "hi @15550000002 and @123"
        );
    }

    fn pn_tokens_of(lens: &ArchiveLens<'_>, text: &str) -> String {
        super::super::pn_tokens(lens, text)
    }
}
