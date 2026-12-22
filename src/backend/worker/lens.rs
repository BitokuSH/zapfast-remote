//! The worker's side of `backend::queries`: it finishes the messages the
//! shared read-only answers return with what it holds and the engine.

use super::Worker;
use crate::backend::queries::{Lens, People};
use crate::i18n::Locale;
use crate::model::Message;

impl Lens for Worker {
    fn polish(&self, message: &mut Message) {
        Worker::polish(self, message);
    }

    fn locale(&self) -> Locale {
        self.locale
    }
}

impl People for Worker {
    fn canonical_id(&self, id: &str) -> String {
        self.canonical_str(id)
    }

    fn own_id(&self) -> String {
        self.me()
    }

    fn is_own(&self, id: &str) -> bool {
        self.is_me(id)
    }

    fn name_of(&self, id: &str) -> Option<String> {
        self.name_for(id)
    }

    fn number_of(&self, user: &str) -> Option<&String> {
        self.lid_to_pn.get(user)
    }
}
