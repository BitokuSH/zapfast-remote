//! Headless ZapFast server.
//!
//! `zapfast-server run [--data-dir <folder>] [--listen <host:port>]` starts
//! the hub over the data directory (or the one `ZAPFAST_DATA_DIR` names) and
//! every account in it, with archive keys in the file `ZAPFAST_KEY_FILE`
//! names, and listens for desktops on the address given (every IPv4
//! interface on port 47130 by default) with the certificate it made on its
//! first start. Until pairing (step 2.4) it admits no desktop. Stop it with
//! a signal. Anything else prints the version.

use std::sync::Arc;

use zapfast::remote::server::listener::{self, ListenerConfig};
use zapfast::remote::server::{self, DataDir, HubConfig, Identity, NoDevices, WhatsApp};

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
        println!("usage: zapfast-server run [--data-dir <folder>] [--listen <host:port>]");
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
    let address = match listener::listen_address(std::env::args_os().skip(2)) {
        Ok(address) => address,
        Err(error) => {
            eprintln!("zapfast-server: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let identity = match Identity::load_or_create(&data.identity_dir()) {
        Ok((identity, made)) => {
            if made {
                log::info!("made the server certificate");
            }
            identity
        }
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
        let (hub, task) = match server::start(data, Arc::new(WhatsApp), HubConfig::default()) {
            Ok(started) => started,
            Err(error) => {
                log::error!("{error}");
                return std::process::ExitCode::FAILURE;
            }
        };
        // Admits nobody until the device store of step 2.4.
        let verifier = Arc::new(NoDevices);
        match listener::listen(
            &address,
            &identity,
            hub.clone(),
            verifier,
            ListenerConfig::default(),
        )
        .await
        {
            Ok(listening) => log::info!("listening on port {}", listening.local_addr().port()),
            Err(error) => {
                log::error!("{error}");
                eprintln!("zapfast-server: {error}");
                hub.shutdown().await;
                return std::process::ExitCode::FAILURE;
            }
        }
        let _ = task.await;
        std::process::ExitCode::SUCCESS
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
