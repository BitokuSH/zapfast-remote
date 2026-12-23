//! The server's data directory (ADR-013): the desktop's layout under one
//! folder, `state/accounts/<id>/` for each account's session, archive and
//! stickers and `cache/accounts/<id>/` for its media and avatars, made by the
//! same [`AppDirs`] the desktop uses, plus `state/server/` for the server's
//! TLS identity. The archive keys stay outside it, in the key file
//! `ZAPFAST_KEY_FILE` names.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::model::AccountId;
use crate::paths::{AccountDirs, AppDirs};

/// The variable naming the data directory, when no `--data-dir` is given.
pub const DATA_DIR_VARIABLE: &str = "ZAPFAST_DATA_DIR";

/// The command-line flag naming the data directory.
pub const DATA_DIR_FLAG: &str = "--data-dir";

/// Why no data directory was chosen. Names no path, so it is safe to log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataDirError {
    /// Neither the flag nor the variable names one.
    Unset,
    /// The flag was given without a folder after it.
    MissingValue,
}

impl fmt::Display for DataDirError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unset => write!(
                formatter,
                "no data directory: pass {DATA_DIR_FLAG} <folder> or set {DATA_DIR_VARIABLE}"
            ),
            Self::MissingValue => write!(formatter, "{DATA_DIR_FLAG} needs a folder"),
        }
    }
}

impl std::error::Error for DataDirError {}

/// The file a running server keeps locked, in the server's own folder.
const RUNNING_FILE: &str = "running.lock";

/// Why a server may not run on a data directory. Names no path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimError {
    /// Another server runs on it.
    Running,
    Io(std::io::ErrorKind),
}

impl fmt::Display for ClaimError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => {
                formatter.write_str("another zapfast-server is running on this data directory")
            }
            Self::Io(kind) => write!(formatter, "the data directory: {kind}"),
        }
    }
}

impl std::error::Error for ClaimError {}

/// A data directory claimed for this process, for as long as it lives.
#[derive(Debug)]
pub struct Claim {
    _lock: std::fs::File,
}

/// Where the server keeps its accounts.
#[derive(Clone, Debug)]
pub struct DataDir {
    root: PathBuf,
    dirs: AppDirs,
}

impl DataDir {
    /// The data directory at `root`, which need not exist yet.
    pub fn at(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let dirs = AppDirs::under(&root);
        Self { root, dirs }
    }

    /// The folder `--data-dir` names among `args` (the program's arguments
    /// after its name), else the one `ZAPFAST_DATA_DIR` names. A server has
    /// no default: its data is the user's archive, so the folder is chosen,
    /// never guessed.
    pub fn choose(
        args: impl IntoIterator<Item = OsString>,
        variable: Option<OsString>,
    ) -> Result<Self, DataDirError> {
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == DATA_DIR_FLAG {
                return match args.next() {
                    Some(value) if !value.is_empty() => Ok(Self::at(value)),
                    _ => Err(DataDirError::MissingValue),
                };
            }
            if let Some(value) = arg
                .to_str()
                .and_then(|arg| arg.strip_prefix(DATA_DIR_FLAG))
                .and_then(|rest| rest.strip_prefix('='))
            {
                return if value.is_empty() {
                    Err(DataDirError::MissingValue)
                } else {
                    Ok(Self::at(value))
                };
            }
        }
        match variable {
            Some(value) if !value.is_empty() => Ok(Self::at(value)),
            _ => Err(DataDirError::Unset),
        }
    }

    /// The data directory of this process: [`DataDir::choose`] with its own
    /// arguments and environment.
    pub fn from_env() -> Result<Self, DataDirError> {
        Self::choose(
            std::env::args_os().skip(1),
            std::env::var_os(DATA_DIR_VARIABLE),
        )
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The folder of the server's own files: its TLS identity
    /// ([`Identity`](super::Identity)) and its paired devices
    /// ([`DeviceStore`](super::DeviceStore)).
    pub fn identity_dir(&self) -> PathBuf {
        self.dirs.state.join("server")
    }

    /// Claims the directory for a server: two on one would each hold the
    /// accounts' WhatsApp sessions, which then fall out with WhatsApp. The
    /// system lets go of it however the process ends.
    pub fn claim(&self) -> Result<Claim, ClaimError> {
        let io = |error: std::io::Error| ClaimError::Io(error.kind());
        self.ensure().map_err(io)?;
        let mut folder = std::fs::DirBuilder::new();
        folder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        folder.create(self.identity_dir()).map_err(io)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let lock = options
            .open(self.identity_dir().join(RUNNING_FILE))
            .map_err(io)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(ClaimError::Running),
            // Some network folders have no locks.
            Err(std::fs::TryLockError::Error(error)) => {
                log::warn!("the data directory cannot be locked: {}", error.kind());
            }
        }
        Ok(Claim { _lock: lock })
    }

    /// The folder of the files desktops upload ([`UploadStore`](super::uploads::UploadStore)),
    /// emptied at every start.
    pub fn uploads_dir(&self) -> PathBuf {
        self.dirs.cache.join("server").join("uploads")
    }

    /// The folder of the snapshots made for replicas
    /// ([`Snapshots`](super::snapshots::Snapshots)), emptied at every start.
    pub fn snapshots_dir(&self) -> PathBuf {
        self.dirs.cache.join("server").join("snapshots")
    }

    /// Creates the state and cache folders, private to the server's user.
    pub fn ensure(&self) -> std::io::Result<()> {
        self.dirs.ensure()
    }

    /// The folders of account `id`.
    pub fn account(&self, id: &AccountId) -> AccountDirs {
        self.dirs.account(id)
    }

    /// The accounts whose state folder exists, in the order they were added.
    /// Anything else under `state/accounts/` is left alone.
    pub fn accounts(&self) -> std::io::Result<Vec<AccountId>> {
        let folder = self.dirs.state.join("accounts");
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if let Some(id) = entry.file_name().to_str().and_then(AccountId::parse) {
                ids.push(id);
            }
        }
        ids.sort_by_key(number);
        Ok(ids)
    }

    /// A folder name for a new account: one past the highest in use, here
    /// or among `known` (accounts being added or removed), so a removed
    /// account's number is not handed out while its folders may remain.
    pub fn next_account<'a>(
        &self,
        known: impl IntoIterator<Item = &'a AccountId>,
    ) -> std::io::Result<AccountId> {
        let on_disk = self.accounts()?;
        let highest = known
            .into_iter()
            .map(number)
            .chain(on_disk.iter().map(number))
            .max()
            .unwrap_or(0);
        Ok(AccountId((highest + 1).to_string()))
    }
}

/// An account folder's number; ids that are too long to count sort last.
pub(super) fn number(id: &AccountId) -> u64 {
    id.as_str().parse().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_flag_wins_over_the_variable() {
        let chosen = DataDir::choose(
            os(&["--data-dir", "/srv/flag"]),
            Some("/srv/variable".into()),
        )
        .unwrap();
        assert_eq!(chosen.root(), Path::new("/srv/flag"));
        let chosen = DataDir::choose(os(&["--data-dir=/srv/eq"]), None).unwrap();
        assert_eq!(chosen.root(), Path::new("/srv/eq"));
        let chosen = DataDir::choose(os(&[]), Some("/srv/variable".into())).unwrap();
        assert_eq!(chosen.root(), Path::new("/srv/variable"));
    }

    #[test]
    fn a_directory_has_one_server_at_a_time() {
        let root = tempfile::tempdir().unwrap();
        let data = DataDir::at(root.path().join("data"));
        let claim = data.claim().unwrap();
        let again = DataDir::at(root.path().join("data"));
        assert_eq!(again.claim().unwrap_err(), ClaimError::Running);
        assert!(ClaimError::Running.to_string().contains("another"));
        assert!(DataDir::at(root.path().join("other")).claim().is_ok());
        drop(claim);
        assert!(again.claim().is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(data.identity_dir())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn a_data_directory_is_never_guessed() {
        assert_eq!(
            DataDir::choose(os(&[]), None).unwrap_err(),
            DataDirError::Unset
        );
        assert_eq!(
            DataDir::choose(os(&[]), Some("".into())).unwrap_err(),
            DataDirError::Unset
        );
        assert_eq!(
            DataDir::choose(os(&["--data-dir"]), None).unwrap_err(),
            DataDirError::MissingValue
        );
        assert_eq!(
            DataDir::choose(os(&["--data-dir="]), None).unwrap_err(),
            DataDirError::MissingValue
        );
    }

    #[test]
    fn accounts_follow_the_desktop_layout() {
        let root = tempfile::tempdir().unwrap();
        let data = DataDir::at(root.path());
        assert!(data.accounts().unwrap().is_empty());
        assert_eq!(data.next_account([]).unwrap(), AccountId::first());

        for id in ["2", "10", "1"] {
            data.account(&AccountId(id.into())).ensure().unwrap();
        }
        // Not accounts: a file, and folders the roster never makes.
        let accounts = root.path().join("state").join("accounts");
        std::fs::write(accounts.join("3"), b"").unwrap();
        std::fs::create_dir(accounts.join("01")).unwrap();
        std::fs::create_dir(accounts.join("tmp")).unwrap();

        let ids = data.accounts().unwrap();
        assert_eq!(
            ids.iter().map(AccountId::as_str).collect::<Vec<_>>(),
            ["1", "2", "10"]
        );
        let dirs = data.account(&AccountId("2".into()));
        assert_eq!(dirs.state, root.path().join("state/accounts/2"));
        assert_eq!(dirs.cache, root.path().join("cache/accounts/2"));
        assert_eq!(data.next_account([]).unwrap().as_str(), "11");
        let removing = AccountId("12".into());
        assert_eq!(data.next_account([&removing]).unwrap().as_str(), "13");
    }
}
