//! Headless ZapFast server.
//!
//! - `zapfast-server run [--data-dir <folder>] [--listen <host:port>]` starts
//!   the hub over the data directory (or the one `ZAPFAST_DATA_DIR` names)
//!   and every account in it, with archive keys in the file
//!   `ZAPFAST_KEY_FILE` names, and listens for desktops on the address given
//!   (every IPv4 interface on port 47130 by default), and for their calls'
//!   sound on the same port over UDP, with the certificate it made on its
//!   first start. Paired desktops are admitted; stop it with a signal.
//! - `zapfast-server pair --address <host[:port]>` prints a pairing secret
//!   for a new desktop, valid for ten minutes and one use. It works while
//!   `run` is serving.
//! - `zapfast-server devices` lists the paired desktops, and
//!   `devices revoke <id>` revokes one, closing its connection to a running
//!   server within a few seconds.
//! - `zapfast-server status` prints the certificate's fingerprint and how
//!   many accounts and devices there are.
//!
//! Anything else prints the version and this usage.

use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::Arc;

use zapfast::remote::server::device_store::{
    DeviceStore, REVOCATION_CHECK, Revoked, watch_revocations,
};
use zapfast::remote::server::listener::{self, DEFAULT_PORT, ListenerConfig};
use zapfast::remote::server::{self, DataDir, HubConfig, Identity, WhatsApp};
use zapfast::remote::wire::DeviceId;

const USAGE: &str = "usage:
  zapfast-server run [--data-dir <folder>] [--listen <host:port>]
  zapfast-server pair --address <host[:port]> [--data-dir <folder>]
  zapfast-server devices [--data-dir <folder>]
  zapfast-server devices revoke <id> [--data-dir <folder>]
  zapfast-server status [--data-dir <folder>] [--listen <host:port>]";

/// The flag naming the address desktops dial, for `pair`.
const ADDRESS_FLAG: &str = "--address";

/// Flags that take a value, skipped when looking for positional arguments.
const VALUE_FLAGS: [&str; 3] = [
    server::data::DATA_DIR_FLAG,
    listener::LISTEN_FLAG,
    ADDRESS_FLAG,
];

/// Keeps this process's memory, which holds the archives' keys and the
/// messages it works on, out of core files and from other programs of the
/// same user. The release build aborts on a panic, which would write one.
fn keep_memory_private() {
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_DUMPABLE takes one integer and no pointer.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

fn main() -> ExitCode {
    keep_memory_private();
    let version = env!("CARGO_PKG_VERSION");
    let command = std::env::args_os().nth(1);
    let args: Vec<OsString> = std::env::args_os().skip(2).collect();
    let result = match command.as_ref().and_then(|command| command.to_str()) {
        Some("run") => return run(version, args),
        Some("pair") => pair(&args),
        Some("devices") => devices(&args),
        Some("status") => status(&args),
        _ => {
            println!(
                "zapfast-server {version} (protocol {})",
                zapfast::remote::PROTOCOL_VERSION
            );
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("zapfast-server: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(version: &'static str, args: Vec<OsString>) -> ExitCode {
    let logging = fastframe_log::Logging::new("zapfast-server", version)
        .filter("warn,zapfast=info,Client=info")
        .redact(redact_protocol);
    if logging.init().is_err() {
        eprintln!("zapfast-server: logging could not start");
    }
    let data = match DataDir::choose(
        args.iter().cloned(),
        std::env::var_os(server::data::DATA_DIR_VARIABLE),
    ) {
        Ok(data) => data,
        Err(error) => {
            eprintln!("zapfast-server: {error}");
            return ExitCode::FAILURE;
        }
    };
    let address = match listener::listen_address(args.iter().cloned()) {
        Ok(address) => address,
        Err(error) => {
            eprintln!("zapfast-server: {error}");
            return ExitCode::FAILURE;
        }
    };
    let _claim = match data.claim() {
        Ok(claim) => claim,
        Err(error) => {
            eprintln!("zapfast-server: {error}");
            return ExitCode::FAILURE;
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
            return ExitCode::FAILURE;
        }
    };
    let store = match DeviceStore::open(&data.identity_dir()) {
        Ok(store) => Arc::new(store),
        Err(error) => {
            eprintln!("zapfast-server: {error}");
            return ExitCode::FAILURE;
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
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async move {
        let (hub, task) = match server::start(data, Arc::new(WhatsApp), HubConfig::default()) {
            Ok(started) => started,
            Err(error) => {
                log::error!("{error}");
                return ExitCode::FAILURE;
            }
        };
        let listening = match listener::listen(
            &address,
            &identity,
            hub.clone(),
            store.clone(),
            ListenerConfig::default(),
        )
        .await
        {
            Ok(listening) => {
                log::info!("listening on port {}", listening.local_addr().port());
                listening
            }
            Err(error) => {
                log::error!("{error}");
                eprintln!("zapfast-server: {error}");
                hub.shutdown().await;
                return ExitCode::FAILURE;
            }
        };
        let watch = watch_revocations(store, hub.clone(), REVOCATION_CHECK);
        let mut task = task;
        tokio::select! {
            () = server::shutdown::requested() => {
                log::info!("stopping");
                drop(watch);
                if server::shutdown::graceful(&listening, &hub, server::shutdown::GRACE).await {
                    let _ = task.await;
                    log::info!("stopped");
                } else {
                    log::warn!("stopping took too long; leaving the rest to the exit");
                    task.abort();
                }
                ExitCode::SUCCESS
            }
            _ = &mut task => ExitCode::SUCCESS,
        }
    })
}

/// Prints a new pairing secret. Stdout is for the operator to copy; nothing
/// here is logged.
fn pair(args: &[OsString]) -> Result<(), String> {
    let data = data_dir(args)?;
    let address = flag_value(args, ADDRESS_FLAG)?.ok_or_else(|| {
        format!("{ADDRESS_FLAG} <host[:port]> names where desktops reach this server")
    })?;
    let address = with_port(&address);
    let (identity, _) =
        Identity::load_or_create(&data.identity_dir()).map_err(|e| e.to_string())?;
    let store = DeviceStore::open(&data.identity_dir()).map_err(|e| e.to_string())?;
    let secret = store
        .create_code(&address, identity.fingerprint())
        .map_err(|e| e.to_string())?;
    println!("{}", *secret.to_text());
    eprintln!(
        "Paste this into ZapFast on the new desktop within {} minutes. It works once.",
        zapfast::remote::pairing::CODE_LIFETIME.as_secs() / 60
    );
    Ok(())
}

fn devices(args: &[OsString]) -> Result<(), String> {
    let data = data_dir(args)?;
    let store = DeviceStore::open(&data.identity_dir()).map_err(|e| e.to_string())?;
    let positional = positional(args);
    match positional.as_slice() {
        [] => {
            let devices = store.devices().map_err(|e| e.to_string())?;
            if devices.is_empty() {
                println!("No paired devices.");
                return Ok(());
            }
            println!(
                "{:<6} {:<24} {:<17} {:<17} STATE",
                "ID", "NAME", "PAIRED (UTC)", "LAST SEEN (UTC)"
            );
            for device in devices {
                let state = match device.revoked {
                    Some(at) => format!("revoked {}", utc(at)),
                    None => "active".to_owned(),
                };
                println!(
                    "{:<6} {:<24} {:<17} {:<17} {state}",
                    device.id.0,
                    device.name.as_deref().unwrap_or("-"),
                    utc(device.created),
                    device.last_seen.map_or_else(|| "-".to_owned(), utc),
                );
            }
            Ok(())
        }
        ["revoke", id] => {
            match store
                .revoke(&DeviceId((*id).to_owned()))
                .map_err(|e| e.to_string())?
            {
                Revoked::Now => println!(
                    "Device {id} is revoked. A running server closes its connection within a few seconds."
                ),
                Revoked::Already => println!("Device {id} was already revoked."),
                Revoked::Unknown => return Err(format!("no device {id}")),
            }
            Ok(())
        }
        _ => Err(format!("unknown devices command\n{USAGE}")),
    }
}

fn status(args: &[OsString]) -> Result<(), String> {
    let data = data_dir(args)?;
    let address = listener::listen_address(args.iter().cloned()).map_err(|e| e.to_string())?;
    println!("version: {}", env!("CARGO_PKG_VERSION"));
    println!("protocol: {}", zapfast::remote::PROTOCOL_VERSION);
    println!("listen address: {address}");
    match Identity::load(&data.identity_dir()).map_err(|e| e.to_string())? {
        Some(identity) => println!("certificate fingerprint: {}", identity.fingerprint()),
        None => println!("certificate fingerprint: none yet (made by the first run or pair)"),
    }
    let accounts = data
        .accounts()
        .map_err(|error| format!("the data directory: {}", error.kind()))?;
    println!("accounts: {}", accounts.len());
    let store = DeviceStore::open(&data.identity_dir()).map_err(|e| e.to_string())?;
    let devices = store.devices().map_err(|e| e.to_string())?;
    let revoked = devices.iter().filter(|d| d.revoked.is_some()).count();
    println!(
        "devices: {} active, {revoked} revoked",
        devices.len() - revoked
    );
    println!(
        "pairing codes waiting: {}",
        store.pending_codes().map_err(|e| e.to_string())?
    );
    Ok(())
}

fn data_dir(args: &[OsString]) -> Result<DataDir, String> {
    DataDir::choose(
        args.iter().cloned(),
        std::env::var_os(server::data::DATA_DIR_VARIABLE),
    )
    .map_err(|error| error.to_string())
}

/// The value of `flag` (`--flag value` or `--flag=value`), if given.
fn flag_value(args: &[OsString], flag: &str) -> Result<Option<String>, String> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else { continue };
        let value = if arg == flag {
            args.next()
                .and_then(|value| value.to_str())
                .map(str::to_owned)
        } else if let Some(value) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            Some(value.to_owned())
        } else {
            continue;
        };
        return match value {
            Some(value) if !value.is_empty() => Ok(Some(value)),
            _ => Err(format!("{flag} needs a value")),
        };
    }
    Ok(None)
}

/// The arguments that are not flags or their values.
fn positional(args: &[OsString]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut args = args.iter().filter_map(|arg| arg.to_str());
    while let Some(arg) = args.next() {
        if VALUE_FLAGS.contains(&arg) {
            args.next();
        } else if !arg.starts_with("--") {
            out.push(arg);
        }
    }
    out
}

/// `address` with the default port when it names none.
fn with_port(address: &str) -> String {
    let has_port = match address.rsplit_once(':') {
        // A bare IPv6 address has colons but no port: it must be bracketed.
        Some((host, port)) => {
            port.parse::<u16>().is_ok() && (!host.contains(':') || host.ends_with(']'))
        }
        None => false,
    };
    if has_port {
        address.to_owned()
    } else {
        format!("{address}:{DEFAULT_PORT}")
    }
}

/// Unix seconds as `YYYY-MM-DD HH:MM` in UTC.
fn utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let minutes = seconds % 86_400 / 60;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        minutes / 60,
        minutes % 60
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    fn os(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn dates_are_utc() {
        assert_eq!(utc(0), "1970-01-01 00:00");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00");
        assert_eq!(utc(1_798_761_599), "2026-12-31 23:59");
    }

    #[test]
    fn addresses_get_the_default_port() {
        assert_eq!(with_port("example.org"), "example.org:47130");
        assert_eq!(with_port("example.org:443"), "example.org:443");
        assert_eq!(with_port("[::1]"), "[::1]:47130");
        assert_eq!(with_port("[::1]:9"), "[::1]:9");
    }

    #[test]
    fn arguments_are_read_around_flags() {
        let args = os(&["--data-dir", "revoke", "revoke", "3", "--address=x"]);
        assert_eq!(positional(&args), ["revoke", "3"]);
        assert_eq!(
            flag_value(&args, ADDRESS_FLAG).unwrap().as_deref(),
            Some("x")
        );
        assert!(flag_value(&os(&["--address"]), ADDRESS_FLAG).is_err());
        assert_eq!(flag_value(&os(&[]), ADDRESS_FLAG).unwrap(), None);
    }

    /// Presence and typing come only from the people at the desktops
    /// (ADR-006, FR-R6): no command or flag of the server may set them.
    #[test]
    fn no_command_sets_presence_or_typing() {
        let usage = USAGE.to_lowercase();
        for word in ["online", "presence", "available", "typing", "composing"] {
            assert!(!usage.contains(word), "the usage offers {word}");
        }
    }
}
