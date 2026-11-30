use super::{Cancellable, append_file, checked_name, invalid_payload};
use crate::{files, sync::LocalRoot};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 200_000;

pub(super) fn seal(
    archive: &mut tar::Builder<impl Write>,
    source: &Path,
    name: &Path,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let root = LocalRoot::open(source)?;
    let mut snapshot = Vec::new();
    for item in walkdir::WalkDir::new(root.path())
        .max_depth(MAX_DEPTH + 1)
        .follow_root_links(false)
        .sort_by_file_name()
    {
        files::check_cancel(cancel)?;
        let item = item.map_err(io::Error::other)?;
        if snapshot.len() >= MAX_ENTRIES || item.depth() > MAX_DEPTH {
            return Err(tree_limit());
        }
        let relative = item
            .path()
            .strip_prefix(root.path())
            .expect("entry under source root");
        for component in relative.iter() {
            let component = component.to_str().ok_or_else(invalid_payload)?;
            checked_name(component.as_bytes())?;
        }
        let source = if relative.as_os_str().is_empty() {
            root.path().to_path_buf()
        } else {
            root.checked_path(relative)?
        };
        let before = files::regular_metadata(&source)?;
        let path = name.join(relative);
        if before.is_dir() {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o700);
            archive.append_data(&mut header, path, io::empty())?;
        } else {
            append_file(archive, &source, &path, &before, cancel)?;
        }
        snapshot.push((relative.to_owned(), before));
    }
    root.verify()?;
    for (relative, before) in snapshot {
        files::check_cancel(cancel)?;
        let path = if relative.as_os_str().is_empty() {
            root.path().to_path_buf()
        } else {
            root.checked_path(&relative)?
        };
        files::ensure_unchanged(&path, &before)?;
    }
    Ok(())
}

pub(super) fn extract<R: Read>(
    entries: tar::Entries<'_, R>,
    stage: &Path,
    name: &str,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let tree = stage.join(name);
    fs::create_dir(&tree)?;
    // The first entry already created the root. Reject alternate roots, links,
    // duplicate names and implicit parents instead of letting tar unpack them.
    for (index, entry) in entries.enumerate() {
        files::check_cancel(cancel)?;
        if index + 1 >= MAX_ENTRIES {
            return Err(tree_limit());
        }
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let name_bytes = entry.path_bytes();
        let bytes = if kind.is_dir() {
            name_bytes.strip_suffix(b"/").unwrap_or(&name_bytes)
        } else {
            &name_bytes
        };
        let path = descendant(bytes, name)?;
        let target = tree.join(path);
        if kind.is_dir() && entry.size() == 0 {
            fs::create_dir(target)?;
        } else if kind.is_file() {
            let mut output = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(target)?;
            let size = entry.size();
            if io::copy(
                &mut Cancellable {
                    reader: &mut entry,
                    cancel,
                },
                &mut output,
            )? != size
            {
                return Err(invalid_payload());
            }
            output.sync_all()?;
        } else {
            return Err(invalid_payload());
        }
    }
    Ok(())
}

fn descendant(bytes: &[u8], root: &str) -> io::Result<PathBuf> {
    let mut names = bytes.split(|byte| *byte == b'/');
    if names.next() != Some(root.as_bytes()) {
        return Err(invalid_payload());
    }
    let mut path = PathBuf::new();
    for (depth, part) in names.enumerate() {
        if depth >= MAX_DEPTH {
            return Err(tree_limit());
        }
        path.push(checked_name(part)?);
    }
    if path.as_os_str().is_empty() {
        return Err(invalid_payload());
    }
    Ok(path)
}

fn tree_limit() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Der verschlüsselte Ordnerbaum überschreitet die Verzeichnis- oder Eintragsgrenze.",
    )
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub(super) fn publish(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let from = wide(source);
    let to = wide(target);
    // SAFETY: Both paths are validated filesystem paths and stay live for the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn publish(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Das sichere Veröffentlichen verschlüsselter Ordnerbäume benötigt Windows.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_entries_must_be_contained_under_one_safe_root() {
        assert_eq!(
            descendant(b"root/data/file.txt", "root").unwrap(),
            PathBuf::from("data").join("file.txt")
        );
        for path in [
            "root",
            "else/file.txt",
            "root/..",
            "root/a/../../outside",
            "root/a\\outside",
            "root/CON.txt",
            "root/file.txt:stream",
            "root//file.txt",
        ] {
            assert!(descendant(path.as_bytes(), "root").is_err(), "{path}");
        }
    }
}
