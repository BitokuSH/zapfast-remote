//! Stopping the server: what a signal runs.
//!
//! The order is the one a quiet stop needs: stop accepting connections,
//! then the hub closes every connection's transport, asks each account's
//! worker to stop (which lets it finish the archive batch it is writing) and
//! waits for them, all within one overall time so a stuck worker cannot keep
//! a container from stopping.

use std::time::Duration;

use super::hub::HubHandle;
use super::listener::Listening;

/// The default overall time: the hub's own wait for workers is 10 seconds.
pub const GRACE: Duration = Duration::from_secs(25);

/// Stops `listening`, then the hub. `true` when everything stopped within
/// `grace`, `false` when time ran out and the rest is left to the process's
/// exit (SQLite rolls back what was cut short).
pub async fn graceful(listening: &Listening, hub: &HubHandle, grace: Duration) -> bool {
    listening.stop();
    tokio::time::timeout(grace, hub.shutdown()).await.is_ok()
}

/// Resolves when the process is asked to stop: SIGTERM or SIGINT on Unix,
/// Ctrl+C elsewhere.
pub async fn requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            log::error!("signal handlers could not be installed");
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
