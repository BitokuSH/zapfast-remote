//! The server's TLS identity (ADR-004): a self-signed ECDSA P-256
//! certificate and its private key, made on first start and kept in the
//! data directory, so the fingerprint that paired desktops pinned stays the
//! same across restarts.
//!
//! Both live in one PEM file, written in one step with mode 0600 on Unix. A
//! file that others may read or write is refused, as the archive key file
//! is, and so is one that holds no certificate or no key: the server never
//! quietly replaces an identity desktops have pinned. To start over, delete
//! the file; every desktop then has to pair again.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use zeroize::Zeroizing;

use crate::remote::tls::{self, Fingerprint};

/// The identity file's name, in [`DataDir::identity_dir`](super::DataDir::identity_dir).
pub const IDENTITY_FILE: &str = "identity.pem";

/// The name the certificate carries. Nothing checks it (ADR-004).
const SUBJECT: &str = "zapfast-server";

/// Why the identity was not loaded or made. Names no path and holds no key,
/// so it is safe to log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityError {
    /// Reading, creating or writing the file failed.
    Io(std::io::ErrorKind),
    /// The file may be read or written by others than its owner.
    OpenToOthers { mode: u32 },
    /// The file does not hold one certificate and its key.
    Malformed,
    /// The certificate could not be made.
    Generate,
    /// TLS refused the certificate or key.
    Tls,
}

impl fmt::Display for IdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(kind) => write!(formatter, "the server identity file: {kind}"),
            Self::OpenToOthers { mode } => write!(
                formatter,
                "the server identity file is open to others (mode {mode:o}); make it 0600"
            ),
            Self::Malformed => formatter.write_str(
                "the server identity file does not hold a certificate and its key; \
                 delete it to make a new one, and pair every desktop again",
            ),
            Self::Generate => formatter.write_str("the server certificate could not be made"),
            Self::Tls => formatter.write_str("TLS refused the server certificate"),
        }
    }
}

impl std::error::Error for IdentityError {}

impl From<std::io::Error> for IdentityError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// The certificate and key the listener serves.
pub struct Identity {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    fingerprint: Fingerprint,
}

impl fmt::Debug for Identity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Identity")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// The identity in `dir`, made there on first use. Also says whether it
    /// was made now.
    pub fn load_or_create(dir: &Path) -> Result<(Self, bool), IdentityError> {
        let path = dir.join(IDENTITY_FILE);
        match read(&path)? {
            Some(pem) => Ok((Self::parse(&pem)?, false)),
            None => {
                let pem = generate()?;
                let identity = Self::parse(pem.as_bytes())?;
                make_dir(dir)?;
                write(&path, pem.as_bytes())?;
                Ok((identity, true))
            }
        }
    }

    /// The identity in `dir`, or `None` when none was made yet. Makes
    /// nothing.
    pub fn load(dir: &Path) -> Result<Option<Self>, IdentityError> {
        read(&dir.join(IDENTITY_FILE))?
            .map(|pem| Self::parse(&pem))
            .transpose()
    }

    fn parse(pem: &[u8]) -> Result<Self, IdentityError> {
        let mut certificates = CertificateDer::pem_slice_iter(pem);
        let certificate = certificates
            .next()
            .ok_or(IdentityError::Malformed)?
            .map_err(|_| IdentityError::Malformed)?;
        if certificates.next().is_some() {
            return Err(IdentityError::Malformed);
        }
        let key = PrivateKeyDer::from_pem_slice(pem).map_err(|_| IdentityError::Malformed)?;
        let fingerprint = Fingerprint::of(certificate.as_ref());
        Ok(Self {
            certificate,
            key,
            fingerprint,
        })
    }

    /// The SHA-256 fingerprint of the certificate, which the pairing secret
    /// carries (ADR-005).
    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    /// The certificate, DER encoded.
    pub fn certificate(&self) -> &CertificateDer<'static> {
        &self.certificate
    }

    /// The listener's TLS setup: TLS 1.3, this certificate alone, no client
    /// certificates (devices authenticate inside, ADR-005). Fails if the key
    /// does not match the certificate.
    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>, IdentityError> {
        let config = rustls::ServerConfig::builder_with_provider(tls::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| IdentityError::Tls)?
            .with_no_client_auth()
            .with_single_cert(vec![self.certificate.clone()], self.key.clone_key())
            .map_err(|_| IdentityError::Tls)?;
        Ok(Arc::new(config))
    }
}

/// A new key and certificate, as one PEM text: key first.
fn generate() -> Result<Zeroizing<String>, IdentityError> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|_| IdentityError::Generate)?;
    let mut params = rcgen::CertificateParams::new(vec![SUBJECT.to_owned()])
        .map_err(|_| IdentityError::Generate)?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, SUBJECT);
    let certificate = params
        .self_signed(&key)
        .map_err(|_| IdentityError::Generate)?;
    let mut pem = Zeroizing::new(key.serialize_pem());
    pem.push_str(&certificate.pem());
    Ok(pem)
}

/// The file's bytes, or `None` when there is none. A file open to others is
/// refused rather than trusted.
fn read(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, IdentityError> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    private(&file.metadata()?)?;
    let mut bytes = Zeroizing::new(Vec::new());
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    Ok(Some(bytes))
}

fn private(metadata: &std::fs::Metadata) -> Result<(), IdentityError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(IdentityError::OpenToOthers { mode: mode & 0o777 });
        }
    }
    #[cfg(not(unix))]
    let _ = metadata;
    Ok(())
}

/// Creates `dir`, private to the server's user where it is new.
fn make_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Writes the new file in one step: a private file beside it is written,
/// synced, then renamed into place.
fn write(path: &Path, bytes: &[u8]) -> Result<(), IdentityError> {
    let mut staging: PathBuf = path.as_os_str().to_owned().into();
    staging.set_extension("pem.new");
    let _ = std::fs::remove_file(&staging);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&staging)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&staging, path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&staging);
        return Err(error.into());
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

    #[test]
    fn made_once_then_reused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("server");
        let (first, made) = Identity::load_or_create(&dir).unwrap();
        assert!(made);
        let (second, made) = Identity::load_or_create(&dir).unwrap();
        assert!(!made);
        let loaded = Identity::load(&dir).unwrap().unwrap();
        assert_eq!(loaded.fingerprint(), first.fingerprint());
        assert!(Identity::load(&root.path().join("none")).unwrap().is_none());
        assert!(!root.path().join("none").exists(), "loading makes nothing");
        assert_eq!(first.fingerprint(), second.fingerprint());
        assert_eq!(first.certificate(), second.certificate());
        assert_eq!(
            second.fingerprint(),
            Fingerprint::of(second.certificate().as_ref())
        );
        second.server_config().unwrap();
        assert!(!dir.join("identity.pem.new").exists());
    }

    #[test]
    fn two_servers_have_different_certificates() {
        let root = tempfile::tempdir().unwrap();
        let (a, _) = Identity::load_or_create(&root.path().join("a")).unwrap();
        let (b, _) = Identity::load_or_create(&root.path().join("b")).unwrap();
        assert_ne!(a.fingerprint(), b.fingerprint());
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_and_a_shared_one_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("server");
        Identity::load_or_create(&dir).unwrap();
        let path = dir.join(IDENTITY_FILE);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        let before = std::fs::read(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(
            Identity::load_or_create(&dir).unwrap_err(),
            IdentityError::OpenToOthers { mode: 0o640 }
        );
        // Refused, not replaced.
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_file_without_both_halves_is_refused_and_kept() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("server");
        Identity::load_or_create(&dir).unwrap();
        let path = dir.join(IDENTITY_FILE);
        let text = std::fs::read_to_string(&path).unwrap();
        let certificate_only = &text[text.find("-----BEGIN CERTIFICATE").unwrap()..];
        for broken in ["", "not a pem file", certificate_only] {
            rewrite(&path, broken);
            assert_eq!(
                Identity::load_or_create(&dir).unwrap_err(),
                IdentityError::Malformed
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        }
    }

    #[test]
    fn debug_shows_only_the_fingerprint() {
        let root = tempfile::tempdir().unwrap();
        let (identity, _) = Identity::load_or_create(root.path()).unwrap();
        let shown = format!("{identity:?}");
        assert!(shown.contains(&identity.fingerprint().to_string()));
        assert!(!shown.contains("key"), "{shown}");
        let pem = std::fs::read_to_string(root.path().join(IDENTITY_FILE)).unwrap();
        assert!(pem.contains("PRIVATE KEY"));
    }

    fn rewrite(path: &Path, text: &str) {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).truncate(true);
        let mut file = options.open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }
}
