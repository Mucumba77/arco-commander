use super::{
    DownloadPhase, DownloadProgress, Entry, Listing, Session, SyncUpload, Url, check_cancel,
    invalid_input,
};
use arco_core::{
    files,
    winscp_crypto::{self, Key},
};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::sync::{
    Arc, Mutex, MutexGuard, TryLockError,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tempfile::NamedTempFile;

mod links;
mod resume;
mod trash;

pub(super) struct View {
    key: Key,
    root: Url,
    cache_id: u64,
    writes: Mutex<()>,
}

static NEXT_CACHE_ID: AtomicU64 = AtomicU64::new(1);

struct Row {
    wire: Entry,
    display: Entry,
    encrypted: bool,
}

impl Row {
    fn new(wire: Entry, key: &Key) -> io::Result<Self> {
        let mut display = wire.clone();
        let name = key.decrypt_name(&wire.name)?;
        let encrypted = name.is_some();
        if let Some(name) = name {
            if wire.directory.is_none() && !wire.symlink {
                return Err(invalid_input(
                    "Verschlüsselte Einträge benötigen reguläre Dateien oder Ordner.",
                ));
            }
            display.name = name;
            display.size = wire.size.map(winscp_crypto::plain_size).transpose()?;
            display.unique = Some(wire.name.clone());
        }
        Ok(Self {
            wire,
            display,
            encrypted,
        })
    }

    fn verify(&self, before: &Entry) -> io::Result<()> {
        if self.display == *before {
            Ok(())
        } else {
            Err(io::Error::other(
                "Der Eintrag im verschlüsselten Serverordner wurde geändert.",
            ))
        }
    }
}

impl View {
    pub(super) fn cache_id(&self) -> u64 {
        self.cache_id
    }

    pub(super) fn root(&self) -> &Url {
        &self.root
    }

    fn raw_session(&self, session: &Session) -> Session {
        let mut raw = session.without_winscp_encryption();
        raw.wire_root = Some(self.root.clone());
        raw
    }

    fn lock(&self, cancel: &AtomicBool) -> io::Result<MutexGuard<'_, ()>> {
        loop {
            check_cancel(cancel)?;
            match self.writes.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(25)),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(io::Error::other("Verschlüsselte Sitzung beendet."));
                }
            }
        }
    }

    fn rows(
        &self,
        raw: &Session,
        wire: &Url,
        strict: bool,
        cancel: &AtomicBool,
    ) -> io::Result<BTreeMap<String, Row>> {
        let mut rows = BTreeMap::new();
        for entry in raw.list_sftp(wire, false, cancel)?.entries {
            check_cancel(cancel)?;
            let row = Row::new(entry, &self.key)?;
            if strict
                && row.display.directory == Some(false)
                && (row.display.size.is_none() || row.display.modified.is_none())
            {
                return Err(invalid_input(
                    "Der SFTP-Server liefert unvollständige Dateiangaben.",
                ));
            }
            if rows.insert(row.display.name.to_lowercase(), row).is_some() {
                return Err(invalid_input(
                    "Mehrdeutige Namen im verschlüsselten Serverordner.",
                ));
            }
        }
        Ok(rows)
    }

    fn directory(&self, raw: &Session, logical: &Url, cancel: &AtomicBool) -> io::Result<Url> {
        raw.validate(logical)?;
        let path = logical
            .path()
            .strip_prefix(self.root.path())
            .ok_or_else(|| {
                invalid_input("Der Pfad liegt außerhalb des verschlüsselten Serverordners.")
            })?;
        let mut wire = self.root.clone();
        for part in path
            .trim_end_matches('/')
            .split('/')
            .filter(|part| !part.is_empty())
        {
            let name = percent_encoding::percent_decode_str(part)
                .decode_utf8()
                .map_err(io::Error::other)?;
            super::check_segment(&name)?;
            let row = self.row(raw, &wire, &name, cancel)?;
            if row.display.directory != Some(true) || row.display.symlink {
                return Err(invalid_input(
                    "Der Pfad enthält keinen regulären Serverordner.",
                ));
            }
            wire = raw.child_directory(&wire, &row.wire.name)?;
        }
        Ok(wire)
    }

    fn row(&self, raw: &Session, parent: &Url, name: &str, cancel: &AtomicBool) -> io::Result<Row> {
        self.rows(raw, parent, false, cancel)?
            .remove(&name.to_lowercase())
            .filter(|row| row.display.name == name)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "Der Eintrag fehlt im verschlüsselten Serverordner.",
                )
            })
    }

    pub(super) fn list(
        &self,
        session: &Session,
        directory: &Url,
        strict: bool,
        cancel: &AtomicBool,
    ) -> io::Result<Listing> {
        let raw = session.without_winscp_encryption();
        let wire = self.directory(&raw, directory, cancel)?;
        self.list_wire(&raw, &wire, strict, cancel)
    }

    pub(super) fn list_for_navigation(
        &self,
        session: &Session,
        directory: &Url,
        cancel: &AtomicBool,
    ) -> io::Result<Listing> {
        let raw = self.raw_session(session);
        session.with_navigation_directory(
            directory,
            || self.directory(&raw, directory, cancel),
            |wire, cached| {
                if cached {
                    raw.validate_cached_sftp_directory(&self.root, wire, cancel)?;
                }
                self.list_wire(&raw, wire, false, cancel)
            },
        )
    }

    fn list_wire(
        &self,
        raw: &Session,
        wire: &Url,
        strict: bool,
        cancel: &AtomicBool,
    ) -> io::Result<Listing> {
        Ok(Listing {
            entries: self
                .rows(raw, wire, strict, cancel)?
                .into_values()
                .map(|row| row.display)
                .collect(),
            format: super::ListFormat::Sftp,
        })
    }

    pub(super) fn receive(
        &self,
        session: &Session,
        url: &Url,
        output: impl Write,
        bound: Option<u64>,
        cancel: &AtomicBool,
        mut report: impl FnMut(Option<DownloadProgress>) -> io::Result<()>,
    ) -> io::Result<()> {
        let parent = session.parent_directory(url)?;
        let name = Session::directory_name(url).ok_or_else(|| invalid_input("Dateiname fehlt."))?;
        let raw = session.without_winscp_encryption();
        let wire = self.directory(&raw, &parent, cancel)?;
        let row = self.row(&raw, &wire, &name, cancel)?;
        if row.display.directory != Some(false) || row.display.symlink {
            return Err(invalid_input("Wähle eine reguläre Serverdatei."));
        }
        let url = raw.file(&wire, &row.wire.name)?;
        if !row.encrypted {
            return raw.receive_sftp_file(&url, output, 0, bound, cancel, |received| {
                report(Some(DownloadProgress {
                    received,
                    total: row.wire.size,
                    phase: DownloadPhase::Receiving,
                }))
            });
        }
        let total = row
            .display
            .size
            .ok_or_else(|| invalid_input("Der Server liefert keine Dateigröße."))?;
        if bound.is_some_and(|bound| total > bound) {
            return Err(invalid_input("Die Datei überschreitet das Downloadlimit."));
        }
        let ciphertext = NamedTempFile::new()?;
        raw.receive_sftp_file(
            &url,
            ciphertext.as_file(),
            0,
            row.wire.size,
            cancel,
            |received| {
                report(Some(DownloadProgress {
                    received: received.saturating_sub(winscp_crypto::OVERHEAD),
                    total: Some(total),
                    phase: DownloadPhase::Receiving,
                }))
            },
        )?;
        report(Some(DownloadProgress {
            received: total,
            total: Some(total),
            phase: DownloadPhase::Verifying,
        }))?;
        let size = self
            .key
            .decrypt_file(ciphertext.reopen()?, output, cancel)?;
        if size != total {
            return Err(io::Error::other(
                "Die entschlüsselte Dateigröße weicht vom Servereintrag ab.",
            ));
        }
        raw.verify_sync_entry(&wire, &row.wire, cancel)?;
        Ok(())
    }

    pub(super) fn upload(
        &self,
        session: &Session,
        directory: &Url,
        upload: SyncUpload<'_>,
        verify_source: impl FnOnce() -> io::Result<()>,
        cancel: &AtomicBool,
    ) -> io::Result<Entry> {
        let _guard = self.lock(cancel)?;
        let raw = self.raw_session(session);
        let wire = self.directory(&raw, directory, cancel)?;
        let mut rows = self.rows(&raw, &wire, true, cancel)?;
        let previous = rows.remove(&upload.name.to_lowercase());
        let encrypted = previous.as_ref().is_none_or(|row| row.encrypted);
        if previous.as_ref().map(|row| &row.display) != upload.expected
            || upload
                .expected
                .is_some_and(|entry| entry.directory != Some(false) || entry.symlink)
        {
            return Err(io::Error::other(
                "Das Ziel im verschlüsselten Serverordner wurde geändert.",
            ));
        }
        if previous.is_some() && raw.connection.recycle_overwrites {
            self.check_trash_root(&raw, cancel)?;
        }
        let name = match &previous {
            Some(previous) => previous.wire.name.clone(),
            None => self.key.encrypt_name(upload.name)?,
        };
        let before = files::regular_metadata(upload.source)?;
        if !before.is_file() || before.len() != upload.size {
            return Err(invalid_input("Die lokale Uploadquelle hat sich geändert."));
        }
        let staged = if encrypted {
            let mut staged = NamedTempFile::new()?;
            let size = self
                .key
                .encrypt_file(File::open(upload.source)?, &mut staged, cancel)?;
            if size != upload.size {
                return Err(invalid_input("Die lokale Uploadquelle hat sich geändert."));
            }
            staged.as_file_mut().flush()?;
            Some(staged)
        } else {
            None
        };
        let size = staged
            .as_ref()
            .map(|file| file.as_file().metadata().map(|meta| meta.len()))
            .transpose()?
            .unwrap_or(upload.size);
        let result = raw.upload_sync_inner(
            &wire,
            SyncUpload {
                source: staged.as_ref().map_or(upload.source, |file| file.path()),
                name: &name,
                expected: previous.as_ref().map(|row| &row.wire),
                size,
                modified_utc: upload.modified_utc,
            },
            || {
                files::ensure_unchanged(upload.source, &before)?;
                let rows = self.rows(&raw, &wire, true, cancel)?;
                if rows
                    .get(&upload.name.to_lowercase())
                    .map(|row| &row.display)
                    != upload.expected
                {
                    return Err(io::Error::other(
                        "Das Ziel im verschlüsselten Serverordner wurde geändert.",
                    ));
                }
                verify_source()
            },
            cancel,
        )?;
        Ok(Row::new(result, &self.key)?.display)
    }

    pub(super) fn create(
        &self,
        session: &Session,
        parent: &Url,
        name: &str,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let _guard = self.lock(cancel)?;
        let raw = session.without_winscp_encryption();
        let wire = self.directory(&raw, parent, cancel)?;
        if self
            .rows(&raw, &wire, true, cancel)?
            .contains_key(&name.to_lowercase())
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Der Zielname ist bereits vorhanden.",
            ));
        }
        raw.create_sync_directory(&wire, &self.key.encrypt_name(name)?, cancel)
    }

    pub(super) fn rename(
        &self,
        session: &Session,
        parent: &Url,
        before: &Entry,
        name: &str,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let _guard = self.lock(cancel)?;
        let raw = session.without_winscp_encryption();
        let wire = self.directory(&raw, parent, cancel)?;
        let mut rows = self.rows(&raw, &wire, true, cancel)?;
        let row = rows
            .remove(&before.name.to_lowercase())
            .ok_or_else(|| invalid_input("Der Servereintrag fehlt."))?;
        row.verify(before)?;
        if before.name == name {
            return Ok(());
        }
        if rows.contains_key(&name.to_lowercase()) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Der Zielname ist bereits vorhanden.",
            ));
        }
        let target = if row.encrypted {
            self.key.encrypt_name(name)?
        } else if name.ends_with(winscp_crypto::SUFFIX) {
            return Err(invalid_input(
                "Die Endung .aesctr.enc ist für verschlüsselte Servereinträge reserviert.",
            ));
        } else {
            name.to_owned()
        };
        raw.rename_sync_entry(&wire, &row.wire, &target, cancel)
    }

    pub(super) fn with_entry<T>(
        &self,
        session: &Session,
        parent: &Url,
        before: &Entry,
        cancel: &AtomicBool,
        operation: impl FnOnce(&Session, &Url, &Entry) -> io::Result<T>,
    ) -> io::Result<T> {
        let raw = self.raw_session(session);
        let wire = self.directory(&raw, parent, cancel)?;
        let row = self.row(&raw, &wire, &before.name, cancel)?;
        row.verify(before)?;
        operation(&raw, &wire, &row.wire)
    }

    pub(super) fn delete(
        &self,
        session: &Session,
        parent: &Url,
        before: &Entry,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let _guard = self.lock(cancel)?;
        self.with_entry(session, parent, before, cancel, |raw, wire, entry| {
            raw.delete_sync_entry(wire, entry, cancel)
        })
    }
}

impl Session {
    pub fn with_winscp_encryption(&self, root: &Url, hex_key: &str) -> io::Result<Self> {
        if !self.is_sftp() || self.is_winscp_encrypted() {
            return Err(invalid_input(
                "Verschlüsselte Serverordner benötigen eine normale SFTP-Sitzung.",
            ));
        }
        let root = self.restore_directory(Some(root.as_str()))?;
        let mut session = self.clone();
        session.winscp_crypto = Some(Arc::new(View {
            key: Key::from_hex(hex_key)?,
            root,
            cache_id: NEXT_CACHE_ID.fetch_add(1, Ordering::Relaxed),
            writes: Mutex::new(()),
        }));
        Ok(session)
    }

    pub fn is_winscp_encrypted(&self) -> bool {
        self.winscp_crypto.is_some()
    }

    pub fn without_winscp_encryption(&self) -> Self {
        let mut session = self.clone();
        session.winscp_crypto = None;
        session
    }
}

pub(super) fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Diese SFTP-Funktion steht in verschlüsselten Serverordnern nicht zur Verfügung.",
    )
}
