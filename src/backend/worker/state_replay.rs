//! `Command::ReplayState`: the account's startup events again, gathered into
//! one `Event::StateReplay`, for a remote window that attaches to a worker
//! already running on a server. Nothing here changes the worker's state.

use super::{Event, Worker};

impl Worker {
    /// Emits what a window needs to draw the account from nothing: our
    /// profile, the link, link previews, contacts, the chat list with its
    /// labels, communities and drafts, the history sync state, the
    /// blocklist and the call that is up. They go through `emit` one by one, so content withheld
    /// during privacy recovery stays withheld, then out together.
    pub(super) fn replay_state(&mut self) {
        let (gathered, replayed) = std::sync::mpsc::channel();
        let events = std::mem::replace(&mut self.events, gathered);
        if self.me_pn.is_some() || self.me_lid.is_some() {
            self.emit(self.me_event());
        }
        self.emit(Event::Link(self.status.clone()));
        self.emit(Event::LinkPreviewsDisabled(self.link_previews_disabled));
        self.emit(Event::Contacts(self.contacts.values().cloned().collect()));
        self.emit_chats();
        self.emit(Event::Syncing(self.syncing));
        self.publish_blocklist(None);
        if let Some(call) = self.call_now() {
            self.emit(Event::Call(Box::new(call)));
        }
        self.events = events;
        self.emit(Event::StateReplay(replayed.try_iter().collect()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_state_comes_back_as_one_event_in_startup_order() {
        let (mut worker, events, _, _) = super::super::receipt_tests::worker();
        let _ = events.try_iter().count();
        worker
            .handle_command(super::super::Command::ReplayState)
            .await;
        let emitted: Vec<Event> = events.try_iter().collect();
        assert_eq!(emitted.len(), 1, "one event, nothing loose");
        let Event::StateReplay(replayed) = &emitted[0] else {
            panic!("a replay");
        };
        let position = |wanted: fn(&Event) -> bool| replayed.iter().position(wanted);
        let link = position(|event| matches!(event, Event::Link(_))).expect("the link");
        let chats = position(|event| matches!(event, Event::Chats(_))).expect("the chats");
        assert!(position(|event| matches!(event, Event::Contacts(_))).is_some());
        assert!(position(|event| matches!(event, Event::Drafts(_))).is_some());
        assert!(link < chats);
        assert!(
            replayed
                .iter()
                .all(|event| !matches!(event, Event::StateReplay(_)))
        );
        assert!(matches!(&replayed[link], Event::Link(status) if *status == worker.status));
    }
}
