//! What a command carries in memory, a pasted picture's pixels or a voice
//! message's samples, made into a file and uploaded like any other (ADR-008):
//! both are far larger than a frame.
//!
//! A picture becomes the JPEG the server's worker would make of its pixels
//! and is sent as a photo that was picked, so any server takes it. A voice
//! message longer than a few seconds becomes a file of samples
//! ([`recording`]), for a server that says it takes them.
//!
//! The files are private, in the account's media cache, each in a folder of
//! its own. One is deleted once the server had time to refuse the send
//! ([`KEEP`]); one handed back to the composer stays until a day later, and
//! so does one a run that ended left.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::backend::Command;
use crate::remote::recording;
use crate::remote::wire::RemoteAccountId;

/// The folder the files are made in, under the account's media cache.
pub(super) const FOLDER: &str = "sending";
/// How long a file that was sent is kept, for a refusal.
pub(super) const KEEP: Duration = Duration::from_secs(10 * 60);
/// How long one is kept that nothing else deletes.
const LEFT: Duration = Duration::from_secs(24 * 60 * 60);

const PICTURE: &str = "picture.jpg";
const VOICE: &str = "voice.pcm";
/// The quality the worker encodes a pasted picture with.
const QUALITY: u8 = 88;

/// How a command goes to the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Plan {
    /// As it is.
    AsItIs,
    /// What it carries becomes a file first.
    File,
    /// Not at all: this server takes no recording as a file.
    ServerTooOld,
}

/// How `command` goes to a server that takes recordings as files or not.
pub(super) fn plan(command: &Command, recordings: bool) -> Plan {
    match command {
        Command::SendImage { .. } => Plan::File,
        Command::SendVoice { samples, .. } if samples.len() > recording::IN_REQUEST => {
            if recordings {
                Plan::File
            } else {
                Plan::ServerTooOld
            }
        }
        _ => Plan::AsItIs,
    }
}

/// What came of making a file for a command.
pub(super) struct Made {
    pub(super) account: RemoteAccountId,
    /// Its place among the account's sends.
    pub(super) slot: u64,
    /// The command as the window gave it, to hand back.
    pub(super) original: Command,
    /// The command to send with the file, and the file.
    pub(super) made: Option<(Command, PathBuf)>,
}

/// Whether `path` is a file made here.
pub(super) fn is_made(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == PICTURE || name == VOICE)
        && path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|name| name == FOLDER)
}

/// Deletes a file made here, with its folder.
pub(super) fn remove(path: &Path) {
    if is_made(path)
        && let Some(folder) = path.parent()
    {
        let _ = std::fs::remove_dir_all(folder);
    }
}

/// Deletes what was left in `folder` long ago.
pub(super) fn clean(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|made| made.elapsed().is_ok_and(|age| age >= LEFT));
        if old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// A new private file called `name` in a new folder under `folder`.
fn create(folder: &Path, name: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    clean(folder);
    let place = folder.join(format!("{:032x}", rand::random::<u128>()));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&place)?;
    let path = place.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&path)?;
    Ok((path, file))
}

/// Writes a new file called `name` with `fill`; nothing is left of one that
/// failed.
fn written(
    folder: &Path,
    name: &str,
    fill: impl FnOnce(std::fs::File) -> std::io::Result<()>,
) -> Option<PathBuf> {
    let made = create(folder, name).and_then(|(path, file)| {
        fill(file).inspect_err(|_| remove(&path))?;
        Ok(path)
    });
    made.inspect_err(|error| {
        log::warn!("a file to send could not be made: {}", error.kind());
    })
    .ok()
}

/// The pixels as the JPEG the worker makes of them.
fn jpeg(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 || pixels.checked_mul(4) != Some(rgba.len() as u64) {
        return None;
    }
    let rgb: Vec<u8> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
        .collect();
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, QUALITY)
        .encode(&rgb, width, height, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(bytes)
}

/// Makes the file of `original` under `folder`: the command to send with it.
/// Takes a while, so not on the connection's task.
pub(super) fn make(folder: &Path, original: &Command) -> Option<(Command, PathBuf)> {
    match original {
        Command::SendImage {
            chat,
            width,
            height,
            rgba,
            view_once,
            caption,
            mentions,
            quoting,
        } => {
            let bytes = jpeg(*width, *height, rgba)?;
            let path = written(folder, PICTURE, |mut file| {
                std::io::Write::write_all(&mut file, &bytes)
            })?;
            let command = Command::SendFiles {
                chat: chat.clone(),
                paths: vec![path.clone()],
                documents: false,
                view_once: *view_once,
                caption: caption.clone(),
                mentions: mentions.clone(),
                quoting: quoting.clone(),
            };
            Some((command, path))
        }
        Command::SendVoice {
            chat,
            samples,
            quoting,
        } if samples.len() as u64 <= recording::LONGEST => {
            let path = written(folder, VOICE, |file| recording::write(file, samples))?;
            let command = Command::SendVoice {
                chat: chat.clone(),
                samples: Vec::new(),
                quoting: quoting.clone(),
            };
            Some((command, path))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(samples: usize) -> Command {
        Command::SendVoice {
            chat: "fixture".into(),
            samples: vec![0.5; samples],
            quoting: None,
        }
    }

    fn picture(width: u32, height: u32, bytes: usize) -> Command {
        Command::SendImage {
            chat: "fixture".into(),
            width,
            height,
            rgba: vec![200; bytes],
            view_once: true,
            caption: Some("fixture".into()),
            mentions: vec!["someone".into()],
            quoting: None,
        }
    }

    #[test]
    fn only_a_long_recording_needs_a_newer_server() {
        assert_eq!(plan(&picture(1, 1, 4), false), Plan::File);
        assert_eq!(plan(&voice(recording::IN_REQUEST), false), Plan::AsItIs);
        let long = voice(recording::IN_REQUEST + 1);
        assert_eq!(plan(&long, false), Plan::ServerTooOld);
        assert_eq!(plan(&long, true), Plan::File);
        assert_eq!(plan(&Command::LoadStarred, true), Plan::AsItIs);
    }

    #[test]
    fn a_picture_becomes_a_private_photo_and_what_is_none_nothing() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(FOLDER);
        let (command, path) = make(&folder, &picture(3, 2, 24)).unwrap();
        let Command::SendFiles {
            paths,
            documents: false,
            view_once: true,
            caption: Some(caption),
            mentions,
            ..
        } = command
        else {
            panic!("a photo");
        };
        assert_eq!(
            (paths, &*caption, mentions),
            (vec![path.clone()], "fixture", vec!["someone".to_owned()])
        );
        let read = image::open(&path).unwrap();
        assert_eq!((read.width(), read.height()), (3, 2));
        assert!(is_made(&path) && !is_made(&root.path().join(PICTURE)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }
        // Fresh ones are not cleaned away.
        clean(&folder);
        assert!(path.exists());
        remove(&path);
        assert!(!path.exists());
        assert!(make(&folder, &picture(3, 2, 23)).is_none());
        assert!(make(&folder, &picture(0, 0, 0)).is_none());
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    }

    #[test]
    fn a_recording_comes_back_as_it_was() {
        let root = tempfile::tempdir().unwrap();
        let samples: Vec<f32> = (0..200_000).map(|n| (n as f32 * 0.01).sin()).collect();
        let original = Command::SendVoice {
            chat: "fixture".into(),
            samples: samples.clone(),
            quoting: None,
        };
        let (_, path) = make(root.path(), &original).unwrap();
        let back = recording::read(&path).unwrap();
        assert_eq!(back.len(), samples.len());
        assert!(
            back.iter()
                .zip(&samples)
                .all(|(a, b)| (a - b).abs() < 1.0 / 32_000.0)
        );
        std::fs::write(&path, [1, 2, 3]).unwrap();
        assert!(recording::read(&path).is_err(), "half a sample");
    }
}
