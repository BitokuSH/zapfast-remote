//! Files in an account's media cache and copies of attachments the person
//! saves, shared by the local worker and a remote account's local side.

use std::io;
use std::path::Path;
#[cfg(any(test, feature = "gui"))]
use std::path::PathBuf;

/// Adds up the files under `dir`, the account's media cache. Downloads still
/// being written (hidden `.part` files) are left out.
pub(crate) fn measure_media(dir: &Path) -> io::Result<crate::model::StorageStats> {
    let mut stats = crate::model::StorageStats::default();
    walk_media(dir, &mut |path, metadata| {
        stats.add(path, metadata.len());
        Ok(())
    })?;
    Ok(stats)
}

/// Deletes the files under `dir`, the account's media cache, leaving the
/// folders and any download still being written.
pub(crate) fn clear_media(dir: &Path) -> io::Result<()> {
    let mut failed = None;
    walk_media(dir, &mut |path, _| {
        if let Err(error) = std::fs::remove_file(path) {
            failed = Some(error);
        }
        Ok(())
    })?;
    failed.map_or(Ok(()), Err)
}

/// Visits every finished file under `dir`, an absent folder being empty.
fn walk_media(
    dir: &Path,
    visit: &mut dyn FnMut(&Path, &std::fs::Metadata) -> io::Result<()>,
) -> io::Result<()> {
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let metadata = entry.metadata()?;
            let path = entry.path();
            if metadata.is_dir() {
                folders.push(path);
            } else if metadata.is_file() && !is_staging(&path) {
                visit(&path, &metadata)?;
            }
        }
    }
    Ok(())
}

/// Whether `path` is a download still being written.
pub(crate) fn is_staging(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    name.starts_with('.') && name.ends_with(".part")
}

/// Copy `source` to `target`, skipping a target that is the source itself:
/// `fs::copy` truncates the destination first, which would empty the file.
#[cfg(any(test, feature = "gui"))]
pub(crate) fn copy_unless_same_file(source: &Path, target: &Path) -> std::io::Result<()> {
    if is_same_file(source, target) {
        return Ok(());
    }
    std::fs::copy(source, target).map(|_| ())
}

/// Whether both paths already name one existing file, through links or case.
#[cfg(any(test, feature = "gui"))]
fn is_same_file(source: &Path, target: &Path) -> bool {
    let (Ok(source_path), Ok(target_path)) = (source.canonicalize(), target.canonicalize()) else {
        return false;
    };
    if source_path == target_path {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (std::fs::metadata(source), std::fs::metadata(target)) {
            return a.dev() == b.dev() && a.ino() == b.ino();
        }
    }
    false
}

/// Reserve each destination atomically, including when another save is racing
/// us. Checking existence before fs::copy could still overwrite a user's file.
#[cfg(any(test, feature = "gui"))]
pub(crate) fn save_album_copy(
    source: &Path,
    folder: &Path,
    name: &str,
) -> std::io::Result<PathBuf> {
    use std::io::ErrorKind;
    let name = Path::new(name)
        .file_name()
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "Invalid attachment name"))?;
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or(name).to_string_lossy();
    let extension = path
        .extension()
        .map(|value| format!(".{}", value.to_string_lossy()))
        .unwrap_or_default();
    let mut input = std::fs::File::open(source)?;
    let mut number = 1usize;
    loop {
        let target = if number == 1 {
            folder.join(name)
        } else {
            folder.join(format!("{stem} ({number}){extension}"))
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
        {
            Ok(mut output) => {
                if let Err(error) = std::io::copy(&mut input, &mut output) {
                    drop(output);
                    let _ = std::fs::remove_file(&target);
                    return Err(error);
                }
                return Ok(target);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(error),
        }
    }
}
