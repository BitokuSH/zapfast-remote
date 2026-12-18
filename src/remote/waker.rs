//! The wake handle the engine is given in a build without a window. The
//! desktop's is `fastframe_shell::Waker`, which repaints the window; this one
//! calls whatever the owner of the worker asked for (the server's hub), or
//! nothing.

use std::sync::Arc;

/// Cross-thread wake handle: each event the worker emits calls it once.
#[derive(Clone, Default)]
pub struct Waker {
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Waker {
    /// A handle that calls `wake` each time it is woken.
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            wake: Some(Arc::new(wake)),
        }
    }

    /// Tells the owner that events are waiting.
    pub fn wake(&self) {
        if let Some(wake) = &self.wake {
            wake();
        }
    }
}

impl std::fmt::Debug for Waker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Waker")
            .field("attached", &self.wake.is_some())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn a_waker_calls_its_owner_and_a_default_one_nothing() {
        let woken = Arc::new(AtomicUsize::new(0));
        let counter = woken.clone();
        let waker = Waker::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        waker.clone().wake();
        waker.wake();
        Waker::default().wake();
        assert_eq!(woken.load(Ordering::Relaxed), 2);
    }
}
