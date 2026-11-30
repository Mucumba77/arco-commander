use super::{compare_prefix, retry_transfer};
use crate::ftp::sync::{Publication, expect_entry, find_entry};
use crate::ftp::{Entry, Session, TransferMode, Url, check_cancel, invalid_input, run};
use arco_core::tools::{Hash, checksum_file};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use tempfile::{Builder, NamedTempFile};

/// Uploads in one tree job share the server's rename checks per directory.
pub struct FtpResumeUploads<'a> {
    session: &'a Session,
    verified: BTreeSet<Url>,
}

impl Session {
    pub fn ftp_resume_uploads(&self) -> FtpResumeUploads<'_> {
        FtpResumeUploads {
            session: self,
            verified: BTreeSet::new(),
        }
    }
}

impl FtpResumeUploads<'_> {
    pub fn upload(
        &mut self,
        parent: &Url,
        source: &Path,
        target: &str,
        cancel: &AtomicBool,
        before_publish: impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        let _navigation = self.session.navigation_mutation();
        let session = self.session;
        if !session.security().is_ftp() || session.is_http_forward_ftp() {
            return Err(invalid_input(
                "Dieser fortsetzbare Ordnerupload benötigt FTP oder FTPS.",
            ));
        }
        session.check_write_name(target)?;
        let url = session.file(parent, target)?;
        let target_id = blake3::hash(
            format!("{}\0{}\0{:?}", url, session.username(), session.security()).as_bytes(),
        );
        let _target = lock_target(target_id)?;
        let source_name = source
            .to_str()
            .ok_or_else(|| io::Error::other("curl benötigt einen Unicode-Dateipfad."))?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
            options.share_mode(FILE_SHARE_READ);
        }
        let file = options.open(source)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(invalid_input(
                "Der fortsetzbare FTP-Upload benötigt eine reguläre Quelldatei.",
            ));
        }
        let size = metadata.len();
        let time = metadata.modified()?;
        let verify = || {
            let now = file.metadata()?;
            if now.len() != size || now.modified()? != time {
                return Err(invalid_input("Die lokale FTP-Quelle hat sich geändert."));
            }
            before_publish()
        };
        let digest = checksum_file(file.try_clone()?, Hash::Blake3, cancel)?;
        verify()?;
        let stage_id = blake3::hash(format!("{target_id}\0{digest}").as_bytes()).to_hex();
        let stage = format!("arco-resume-{}.part", &stage_id[..32]);
        if stage.eq_ignore_ascii_case(target) {
            return Err(invalid_input(
                "Der FTP-Zielname kollidiert mit der Teildatei.",
            ));
        }
        let stage_url = session.file(parent, &stage)?;
        let time = session.preserve_transfer_time(false).then(|| {
            chrono::DateTime::<chrono::Utc>::from(time)
                .format("%Y%m%d%H%M%S")
                .to_string()
        });
        let publish = Publication {
            name: target,
            size,
            expected: None,
            modified_utc: time.as_deref(),
        };
        retry_transfer(cancel, &mut |_| {}, |_| {
            let listing = session.list_sync(parent, cancel)?;
            expect_entry(&listing, target, None)?;
            if !self.verified.contains(parent) {
                verify_protected_rename(session, parent, cancel)?;
                self.verified.insert(parent.clone());
            }
            let previous = find_entry(&listing, &stage)?;
            let offset = match previous {
                Some(entry) => verify_prefix(session, parent, entry, &stage, source, size, cancel)?,
                None => 0,
            };
            verify()?;
            if offset == 0 && (size > 0 || previous.is_none()) {
                // An initial STOR or a restart of the verified empty draft never uses the final name.
                session.send_file(&stage_url, source, TransferMode::Binary, cancel)?;
            } else if offset < size {
                run(
                    session.transfer_command(&stage_url)?,
                    &[
                        "--continue-at",
                        &offset.to_string(),
                        "--upload-file",
                        source_name,
                    ],
                    None,
                    cancel,
                )?;
            }
            let listing = session.list_sync(parent, cancel)?;
            let entry = find_entry(&listing, &stage)?
                .filter(|entry| entry.size == Some(size))
                .ok_or_else(|| {
                    invalid_input("Die FTP-Teildatei hat nach dem Upload eine unerwartete Größe.")
                })?;
            verify_prefix(session, parent, entry, &stage, source, size, cancel)?;
            verify()?;
            check_cancel(cancel)?;
            session
                .publish_sync_stage(parent, &stage, publish, cancel)
                .map(|_| ())
        })
    }
}

fn lock_target(id: blake3::Hash) -> io::Result<File> {
    let directory = std::env::temp_dir().join("arco-ftp-resume");
    fs::create_dir_all(&directory)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(format!("{id}.lock")))?;
    lock.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "Arco bearbeitet diesen FTP-Upload bereits.",
        ),
        TryLockError::Error(error) => error,
    })?;
    Ok(lock)
}

fn verify_prefix(
    session: &Session,
    parent: &Url,
    entry: &Entry,
    stage: &str,
    source: &Path,
    maximum: u64,
    cancel: &AtomicBool,
) -> io::Result<u64> {
    let size = entry
        .size
        .filter(|size| *size <= maximum)
        .filter(|_| entry.name == stage && !entry.symlink && entry.directory == Some(false))
        .ok_or_else(|| {
            invalid_input("Die FTP-Teildatei ist keine reguläre Datei in der erwarteten Größe.")
        })?;
    if size > 0 {
        let temporary = NamedTempFile::new()?;
        session.fetch_sync(parent, entry, temporary.as_file(), cancel)?;
        compare_prefix(source, temporary.path(), size, cancel)?;
    }
    Ok(size)
}

fn verify_protected_rename(
    session: &Session,
    directory: &Url,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let first = Builder::new()
        .prefix("arco-rename-")
        .suffix(".part")
        .tempfile()?;
    let second = Builder::new()
        .prefix("arco-rename-")
        .suffix(".part")
        .tempfile()?;
    std::fs::write(first.path(), b"A")?;
    std::fs::write(second.path(), b"BB")?;
    let a = first
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("ASCII probe name");
    let b = second
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("ASCII probe name");
    let listing = session.list_sync(directory, cancel)?;
    expect_entry(&listing, a, None)?;
    expect_entry(&listing, b, None)?;
    let url = session.file(directory, a)?;
    let probe = (|| {
        session.send_file(&url, first.path(), TransferMode::Binary, cancel)?;
        session.rename_in_directory(directory, a, b, cancel)?;
        session.send_file(&url, second.path(), TransferMode::Binary, cancel)?;
        let listing = session.list_sync(directory, cancel)?;
        let first = find_entry(&listing, a)?.filter(|entry| entry.size == Some(2));
        let second = find_entry(&listing, b)?.filter(|entry| entry.size == Some(1));
        if first.is_none() || second.is_none() {
            return Err(unsupported_rename());
        }
        match session.rename_in_directory(directory, b, a, cancel) {
            Ok(()) => return Err(unsupported_rename()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
                ) =>
            {
                ()
            }
            Err(error) => return Err(error),
        }
        let after = session.list_sync(directory, cancel)?;
        expect_entry(&after, a, first)?;
        expect_entry(&after, b, second)
    })();
    let cleanup = AtomicBool::new(false);
    let cleanup = (|| {
        let listing = session.list_sync(directory, &cleanup)?;
        for name in [a, b] {
            if let Some(entry) = find_entry(&listing, name)? {
                if entry.name != name
                    || entry.symlink
                    || entry.directory != Some(false)
                    || !matches!(entry.size, Some(0..=2))
                {
                    return Err(io::Error::other("Ein FTP-Prüfeintrag wurde verändert."));
                }
                session.delete_sync_entry(directory, entry, &cleanup)?;
            }
        }
        Ok(())
    })();
    if let Err(error) = cleanup {
        return Err(io::Error::other(format!(
            "FTP-Prüfdateien konnten nicht sicher entfernt werden: {a}, {b}. {error}"
        )));
    }
    probe
}

fn unsupported_rename() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Der FTP-Server schützt belegte Namen beim Umbenennen nicht. Der fortsetzbare Ordnerupload wurde vor der Veröffentlichung gestoppt.",
    )
}
