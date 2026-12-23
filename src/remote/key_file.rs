//! The server's archive key store (ADR-013): a private file instead of the
//! OS keyring, which a headless server does not have.
//!
//! The file is named by `ZAPFAST_KEY_FILE`. It is created on first use, with
//! mode 0600 on Unix, and a file that others can read is refused. Each line
//! holds one key: `<service> <user> <hex secret>`, the user being the
//! archive's keyring identity, a digest that names no path, number or person.
//! The archive code reaches it through keyring-core's `CredentialStoreApi`,
//! as it reaches the OS keyring on a desktop, so it keeps the same rules: an
//! encrypted archive whose key is missing stops its account, and nothing ever
//! replaces it with a new, empty archive.
//!
//! Keep the file away from the data it protects (a mounted secret) and back it
//! up: without it the archives cannot be read. Adding an account writes its
//! key here, so the file must be writable then.

use std::any::Any;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use keyring_core::api::{CredentialApi, CredentialStoreApi};
use keyring_core::{Credential, Entry, Error, Result};
use zeroize::Zeroizing;

/// The variable naming the key file.
pub const KEY_FILE_VARIABLE: &str = "ZAPFAST_KEY_FILE";

/// The service archive keys are filed under.
const ARCHIVE_SERVICE: &str = "rocks.zapfast.ZapFast";

/// First line of a new key file.
const HEADER: &str = "# ZapFast archive keys. Keep this file private and backed up: without it the archives cannot be read.\n";

/// One writer at a time: every account's worker may add its key at once.
static WRITING: Mutex<()> = Mutex::new(());

/// Archive keys kept in one private file.
#[derive(Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    /// The store in the file `ZAPFAST_KEY_FILE` names. Without the variable
    /// there is no store, and no archive opens.
    pub fn from_env() -> Result<Arc<Self>> {
        match std::env::var_os(KEY_FILE_VARIABLE) {
            Some(path) if !path.is_empty() => Ok(Self::at(PathBuf::from(path))),
            _ => Err(Error::NoStorageAccess(
                format!("{KEY_FILE_VARIABLE} does not name the archive key file").into(),
            )),
        }
    }

    /// The store in the file at `path`, which need not exist yet.
    pub fn at(path: PathBuf) -> Arc<Self> {
        Arc::new(Self { path })
    }
}

impl Store {
    /// Gives the archive at `archive` its key again when its folder has
    /// another name than the one its key is filed under, as after a backup
    /// was restored to another place: the name is a digest of the folder.
    /// Every key in the file is tried, and the one that opens the archive is
    /// filed under the new name too. Whether that was done; an archive whose
    /// key is known, or whose key is not here at all, is left as it is.
    pub fn adopt(&self, archive: &Path) -> anyhow::Result<bool> {
        use crate::archive::{archive_key_identity, feed};
        if !archive.try_exists()? {
            return Ok(false);
        }
        let identity = archive_key_identity(archive)?;
        let entry = self.build(ARCHIVE_SERVICE, &identity, None)?;
        match entry.get_secret() {
            Err(Error::NoEntry) => {}
            Ok(_) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let Some(text) = read(&self.path)? else {
            return Ok(false);
        };
        for line in text.lines() {
            let mut words = line.split_whitespace();
            if words.next() != Some(ARCHIVE_SERVICE) {
                continue;
            }
            let Some(secret) = words.nth(1).and_then(decode).map(Zeroizing::new) else {
                continue;
            };
            if let Ok(key) = <&[u8; 32]>::try_from(secret.as_slice())
                && feed::opens(archive, key)
            {
                entry.set_secret(key)?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl CredentialStoreApi for Store {
    fn vendor(&self) -> String {
        "ZapFast key file".to_owned()
    }

    fn id(&self) -> String {
        "zapfast-key-file".to_owned()
    }

    fn build(
        &self,
        service: &str,
        user: &str,
        _modifiers: Option<&HashMap<&str, &str>>,
    ) -> Result<Entry> {
        for (name, value) in [("service", service), ("user", user)] {
            if value.is_empty() || value.chars().any(char::is_whitespace) {
                return Err(Error::Invalid(
                    name.to_owned(),
                    "must be one word, not empty".to_owned(),
                ));
            }
        }
        let credential: Arc<Credential> = Arc::new(Key {
            path: self.path.clone(),
            service: service.to_owned(),
            user: user.to_owned(),
        });
        Ok(Entry::new_with_credential(credential))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// One key in the file.
#[derive(Debug)]
struct Key {
    path: PathBuf,
    service: String,
    user: String,
}

impl Key {
    /// Whether `line` is this key's, and if so its secret's hex digits.
    fn find<'a>(&self, line: &'a str) -> Option<&'a str> {
        let mut words = line.split_whitespace();
        (words.next() == Some(self.service.as_str()) && words.next() == Some(self.user.as_str()))
            .then(|| words.next().unwrap_or_default())
    }

    /// The file with this key's line replaced, added, or (`None`) taken out.
    fn rewrite(&self, secret: Option<&[u8]>) -> Result<bool> {
        let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
        let text = read(&self.path)?.unwrap_or_else(|| Zeroizing::new(HEADER.to_owned()));
        let mut out = Zeroizing::new(String::with_capacity(text.len() + 160));
        let mut found = false;
        for line in text.lines() {
            if self.find(line).is_some() {
                found = true;
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        if let Some(secret) = secret {
            out.push_str(&self.service);
            out.push(' ');
            out.push_str(&self.user);
            out.push(' ');
            for byte in secret {
                out.push_str(&format!("{byte:02x}"));
            }
            out.push('\n');
        } else if !found {
            return Ok(false);
        }
        write(&self.path, out.as_bytes())?;
        Ok(found)
    }
}

impl CredentialApi for Key {
    fn set_secret(&self, secret: &[u8]) -> Result<()> {
        self.rewrite(Some(secret)).map(|_| ())
    }

    fn get_secret(&self) -> Result<Vec<u8>> {
        let text = read(&self.path)?.ok_or(Error::NoEntry)?;
        let hex = text
            .lines()
            .find_map(|line| self.find(line))
            .ok_or(Error::NoEntry)?;
        decode(hex).ok_or_else(|| {
            Error::BadStoreFormat(format!("a key in {} is not hexadecimal", KEY_FILE_VARIABLE))
        })
    }

    fn delete_credential(&self) -> Result<()> {
        if self.rewrite(None)? {
            Ok(())
        } else {
            Err(Error::NoEntry)
        }
    }

    fn get_credential(&self) -> Result<Option<Arc<Credential>>> {
        self.get_secret().map(|_| None)
    }

    fn get_specifiers(&self) -> Option<(String, String)> {
        Some((self.service.clone(), self.user.clone()))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn decode(hex: &str) -> Option<Vec<u8>> {
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect()
}

fn storage(error: impl std::fmt::Display) -> Error {
    Error::NoStorageAccess(format!("the archive key file: {error}").into())
}

/// The key file's text, or `None` when there is no file yet. A file others
/// may read is refused rather than trusted.
fn read(path: &Path) -> Result<Option<Zeroizing<String>>> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(storage(error)),
    };
    private(&file.metadata().map_err(storage)?)?;
    let mut text = Zeroizing::new(String::new());
    std::io::Read::read_to_string(&mut file, &mut text).map_err(storage)?;
    Ok(Some(text))
}

/// Refuses a key file that anyone but its owner may read or write.
fn private(metadata: &std::fs::Metadata) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(Error::NoStorageAccess(
                format!(
                    "{KEY_FILE_VARIABLE} is open to others (mode {:o}); make it 0600",
                    mode & 0o777
                )
                .into(),
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = metadata;
    Ok(())
}

/// Replaces the key file in one step: a private file beside it is written,
/// synced, then renamed over it, so a crash leaves the old file or the new
/// one, never half of either.
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| storage("it names no file"))?;
    let mut staging = path.as_os_str().to_owned();
    staging.push(".new");
    let staging = PathBuf::from(staging);
    let _ = std::fs::remove_file(&staging);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&staging).map_err(storage)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&staging, path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&staging);
        return Err(storage(format!("{error} ({})", name.to_string_lossy())));
    }
    if let Some(parent) = path.parent()
        && let Ok(directory) = std::fs::File::open(parent)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &tempfile::TempDir) -> (Arc<Store>, PathBuf) {
        let path = dir.path().join("keys");
        (Store::at(path.clone()), path)
    }

    #[test]
    fn keys_are_kept_per_archive_and_the_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store(&dir);
        let first = store
            .build("rocks.zapfast.ZapFast", "archive-a", None)
            .unwrap();
        let second = store
            .build("rocks.zapfast.ZapFast", "archive-b", None)
            .unwrap();
        assert!(matches!(first.get_secret(), Err(Error::NoEntry)));
        assert!(!path.exists(), "reading creates nothing");

        first.set_secret(&[1; 32]).unwrap();
        second.set_secret(&[2; 32]).unwrap();
        assert_eq!(first.get_secret().unwrap(), vec![1; 32]);
        assert_eq!(second.get_secret().unwrap(), vec![2; 32]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Another store on the same file reads the same keys.
        let again = Store::at(path.clone())
            .build("rocks.zapfast.ZapFast", "archive-a", None)
            .unwrap();
        assert_eq!(again.get_secret().unwrap(), vec![1; 32]);

        first.set_secret(&[3; 32]).unwrap();
        assert_eq!(first.get_secret().unwrap(), vec![3; 32]);
        assert_eq!(second.get_secret().unwrap(), vec![2; 32]);

        first.delete_credential().unwrap();
        assert!(matches!(first.get_secret(), Err(Error::NoEntry)));
        assert!(matches!(first.delete_credential(), Err(Error::NoEntry)));
        assert_eq!(second.get_secret().unwrap(), vec![2; 32]);
        assert!(!dir.path().join("keys.new").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_key_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store(&dir);
        let entry = store
            .build("rocks.zapfast.ZapFast", "archive-a", None)
            .unwrap();
        entry.set_secret(&[1; 32]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = entry.get_secret().unwrap_err();
        assert!(matches!(error, Error::NoStorageAccess(_)), "{error}");
        assert!(error.to_string().contains("0600"), "{error}");
        assert!(entry.set_secret(&[2; 32]).is_err(), "nor written to");
    }

    #[test]
    fn a_broken_key_is_an_error_not_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store(&dir);
        write(&path, b"rocks.zapfast.ZapFast archive-a zz\n").unwrap();
        let entry = store
            .build("rocks.zapfast.ZapFast", "archive-a", None)
            .unwrap();
        assert!(matches!(entry.get_secret(), Err(Error::BadStoreFormat(_))));
        assert!(
            store
                .build("rocks.zapfast.ZapFast", "two words", None)
                .is_err(),
            "a name with a space could not be read back"
        );
    }

    /// A backup of the data and the keys restored to another folder, whose
    /// name the keys are not filed under.
    #[test]
    fn a_moved_archive_gets_its_own_key_back() {
        use crate::archive::{Archive, archive_key_identity};
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store(&dir);
        let archive = |place: &str, id: &str| {
            let folder = dir.path().join(place).join("state/accounts").join(id);
            std::fs::create_dir_all(&folder).unwrap();
            folder.join("archive.db")
        };
        let keys = [("1", [21; 32]), ("2", [22; 32])];
        for (id, key) in &keys {
            let old = archive("old", id);
            Archive::open_encrypted_for_test(&old, key).unwrap();
            store
                .build(ARCHIVE_SERVICE, &archive_key_identity(&old).unwrap(), None)
                .unwrap()
                .set_secret(key)
                .unwrap();
            std::fs::copy(&old, archive("new", id)).unwrap();
        }
        for (id, key) in &keys {
            let new = archive("new", id);
            assert!(store.adopt(&new).unwrap());
            let entry = store
                .build(ARCHIVE_SERVICE, &archive_key_identity(&new).unwrap(), None)
                .unwrap();
            assert_eq!(entry.get_secret().unwrap(), key);
            assert!(!store.adopt(&new).unwrap(), "once is enough");
            assert!(!store.adopt(&archive("old", id)).unwrap());
        }

        // Without its key the archive stays as it is, and gets no other.
        let lost = archive("new", "3");
        Archive::open_encrypted_for_test(&lost, &[23; 32]).unwrap();
        let bytes = std::fs::read(&lost).unwrap();
        let file = std::fs::read(&path).unwrap();
        assert!(!store.adopt(&lost).unwrap());
        assert_eq!(std::fs::read(&lost).unwrap(), bytes);
        assert_eq!(std::fs::read(&path).unwrap(), file);
        assert!(!store.adopt(&archive("new", "4")).unwrap(), "no archive");
    }

    #[test]
    fn without_the_variable_there_is_no_store() {
        // The variable is read, never set, here: other tests may run beside this one.
        if std::env::var_os(KEY_FILE_VARIABLE).is_none() {
            assert!(matches!(Store::from_env(), Err(Error::NoStorageAccess(_))));
        }
    }
}
