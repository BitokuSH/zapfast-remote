//! Headless ZapFast server.
//!
//! `zapfast-server run [--data-dir <folder>]` starts the hub over the data
//! directory (or the one `ZAPFAST_DATA_DIR` names) and every account in it,
//! with archive keys in the file `ZAPFAST_KEY_FILE` names. Until the listener
//! of step 2.3 no desktop can connect, so this only keeps the accounts'
//! links up; stop it with a signal. Anything else prints the version.

use std::sync::Arc;

use zapfast::remote::server::{self, DataDir, HubConfig, WhatsApp};

fn main() -> std::process::ExitCode {
    let version = env!("CARGO_PKG_VERSION");
    if std::env::args_os()
        .nth(1)
        .is_none_or(|command| command != "run")
    {
        println!(
            "zapfast-server {version} (protocol {})",
            zapfast::remote::PROTOCOL_VERSION
        );
        println!("usage: zapfast-server run [--data-dir <folder>]");
        return std::process::ExitCode::SUCCESS;
    }
    let logging = fastframe_log::Logging::new("zapfast-server", version)
        .filter("warn,zapfast=info,Client=info")
        .redact(redact_protocol);
    if logging.init().is_err() {
        eprintln!("zapfast-server: logging could not start");
    }
    let data = match DataDir::choose(
        std::env::args_os().skip(2),
        std::env::var_os(server::data::DATA_DIR_VARIABLE),
    ) {
        Ok(data) => data,
        Err(error) => {
            eprintln!("zapfast-server: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .thread_name("zapfast-hub")
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("zapfast-server: no async runtime: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    runtime.block_on(async move {
        match server::start(data, Arc::new(WhatsApp), HubConfig::default()) {
            Ok((_handle, task)) => {
                let _ = task.await;
                std::process::ExitCode::SUCCESS
            }
            Err(error) => {
                log::error!("{error}");
                std::process::ExitCode::FAILURE
            }
        }
    })
}

/// The library's protocol lines, reduced to their category, as the desktop
/// logs them: they can name accounts and contacts.
fn redact_protocol(
    record: &log::Record<'_>,
    message: &str,
) -> Option<std::borrow::Cow<'static, str>> {
    use zapfast::diagnostics::{is_protocol_target, protocol_summary};
    (is_protocol_target(record.target())
        || is_protocol_target(record.module_path().unwrap_or_default()))
    .then(|| protocol_summary(message))
}
