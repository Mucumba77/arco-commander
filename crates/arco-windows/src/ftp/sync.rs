use super::{
    Entry, Listing, Security, Session, TransferMode, Url, check_cancel, check_segment, run,
};
use std::fs::File;
use std::io;
use std::path::{Component, Path};
use std::sync::atomic::AtomicBool;

mod trash;

pub struct SyncUpload<'a> {
    pub source: &'a Path,
    pub name: &'a str,
    pub expected: Option<&'a Entry>,
    pub size: u64,
    pub modified_utc: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(super) struct Publication<'a> {
    pub name: &'a str,
    pub expected: Option<&'a Entry>,
    pub size: u64,
    pub modified_utc: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub struct SyncChecksum {
    command: &'static str,
    algorithm: &'static str,
    hex_len: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UnixMetadata {
    pub mode: Option<u16>,
    pub owner: Option<u32>,
    pub group: Option<u32>,
}

impl UnixMetadata {
    pub fn validate(self, security: Security) -> io::Result<()> {
        if self.mode.is_some_and(|mode| mode > 0o7777)
            || self.owner == Some(u32::MAX)
            || self.group == Some(u32::MAX)
            || (self.mode.is_none() && self.owner.is_none() && self.group.is_none())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Gib gültige Rechte, eine UID oder eine GID ein.",
            ));
        }
        if !security.is_ssh() && (self.owner.is_some() || self.group.is_some()) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Besitzer und Gruppe benötigen SFTP oder SCP.",
            ));
        }
        if !security.is_ssh() && !security.is_ftp() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Der Server stellt hier keine Unix-Rechte bereit.",
            ));
        }
        Ok(())
    }
}

impl Session {
    pub fn set_sync_modified(
        &self,
        directory: &Url,
        expected: &Entry,
        timestamp: &str,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let _navigation = self.navigation_mutation();
        if expected.directory != Some(false)
            || timestamp.len() != 14
            || !timestamp.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Ungültige Datei oder UTC-Änderungszeit.",
            ));
        }
        if self.security().is_ssh() {
            return self.set_ssh_modified(directory, expected, timestamp, cancel);
        }
        if self.security().is_ftp() {
            self.verify_sync_entry(directory, expected, cancel)?;
            self.set_ftp_upload_modified(directory, &expected.name, timestamp, cancel)?;
            let listing = self.list_sync(directory, cancel)?;
            let actual = listing.regular_file(&expected.name)?;
            if actual.size != expected.size || actual.unique != expected.unique {
                return Err(io::Error::other(
                    "Die Serverdatei hat sich beim Setzen der Änderungszeit geändert.",
                ));
            }
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Dieses Protokoll unterstützt hier keine Server-Zeitstempeländerung.",
        ))
    }

    pub(super) fn set_ftp_upload_modified(
        &self,
        directory: &Url,
        name: &str,
        stamp: &str,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        check_quote_name(name)?;
        self.quote_in_directory(directory, &[&format!("+MFMT {stamp} {name}")], cancel)?;
        let listing = self.list_sync(directory, cancel)?;
        let current = listing.regular_file(name)?;
        if !current
            .modified
            .as_deref()
            .is_some_and(|time| time.split('.').next() == Some(stamp))
        {
            return Err(io::Error::other(
                "Der FTP-Server hat die Änderungszeit nicht bestätigt.",
            ));
        }
        Ok(())
    }
    pub fn directory_url(&self, address: &str) -> io::Result<Url> {
        let mut directory = Url::parse(address).map_err(io::Error::other)?;
        self.validate(&directory)?;
        if !directory.path().ends_with('/') {
            directory
                .path_segments_mut()
                .map_err(|_| io::Error::other("Ungültiger FTP-Ordner."))?
                .push("");
        }
        Ok(directory)
    }

    pub fn directory_name(directory: &Url) -> Option<String> {
        let name = directory
            .path_segments()?
            .rfind(|segment| !segment.is_empty())?;
        percent_encoding::percent_decode_str(name)
            .decode_utf8()
            .ok()
            .map(|value| value.into_owned())
    }

    pub fn directory_path(directory: &Url) -> String {
        percent_encoding::percent_decode_str(directory.path())
            .decode_utf8_lossy()
            .into_owned()
    }

    pub fn parent_directory(&self, directory: &Url) -> io::Result<Url> {
        self.validate(directory)?;
        if let Some(view) = &self.winscp_crypto
            && directory.path().trim_end_matches('/') == view.root().path().trim_end_matches('/')
        {
            return Ok(view.root().clone());
        }
        if self.security() == Security::WebDav && directory == &self.connection.url {
            return Ok(directory.clone());
        }
        let mut parent = directory.clone();
        parent
            .path_segments_mut()
            .map_err(|_| io::Error::other("Ungültiger FTP-Ordner."))?
            .pop_if_empty()
            .pop()
            .push("");
        Ok(parent)
    }

    pub fn relative_directory(&self, base: &Url, relative: &Path) -> io::Result<Url> {
        self.validate(base)?;
        let mut url = base.clone();
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| io::Error::other("Ungültiger FTP-Ordner."))?;
        segments.pop_if_empty();
        for part in relative.components() {
            let Component::Normal(name) = part else {
                return Err(io::Error::other(
                    "FTP-Unterordner müssen relativ zum gewählten Ordner sein.",
                ));
            };
            let name = name
                .to_str()
                .ok_or_else(|| io::Error::other("FTP-Pfade benötigen Unicode."))?;
            check_segment(name)?;
            segments.push(name);
        }
        segments.push("");
        drop(segments);
        Ok(url)
    }

    pub fn child_directory(&self, base: &Url, name: &str) -> io::Result<Url> {
        self.validate(base)?;
        check_segment(name)?;
        let mut child = base.clone();
        child
            .path_segments_mut()
            .map_err(|_| super::invalid_input("Ungültiger Serverordner."))?
            .pop_if_empty()
            .push(name)
            .push("");
        Ok(child)
    }

    pub fn list_sync(&self, directory: &Url, cancel: &AtomicBool) -> io::Result<Listing> {
        if self.is_http_forward_ftp() {
            return self.list(directory, cancel);
        }
        if self.is_sftp() {
            return self.list_sftp(directory, true, cancel);
        }
        if !self.security().is_ftp() {
            return self.list(directory, cancel);
        }
        let result = run(
            self.command(directory)?,
            &["--request", "MLSD", "--max-time", "60"],
            None,
            cancel,
        );
        let bytes = result.map_err(|error| {
            if error.kind() == io::ErrorKind::Unsupported {
                io::Error::new(
                    error.kind(),
                    format!("Der FTP-Abgleich benötigt MLSD. {error}"),
                )
            } else {
                error
            }
        })?;
        self.parse_listing(&bytes, true)
    }

    pub fn fetch_sync(
        &self,
        directory: &Url,
        expected: &Entry,
        output: &File,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        self.fetch_sync_with_progress(directory, expected, output, cancel, |_| {})
    }

    pub fn fetch_sync_with_progress(
        &self,
        directory: &Url,
        expected: &Entry,
        output: &File,
        cancel: &AtomicBool,
        mut progress: impl FnMut(super::DownloadProgress),
    ) -> io::Result<()> {
        if expected.directory != Some(false)
            || expected.size.is_none() && !self.is_http_forward_ftp()
        {
            return Err(io::Error::other(
                "Für den Download fehlt eine reguläre FTP-Datei mit erwarteter Größe.",
            ));
        }
        let size = expected.size;
        self.verify_sync_entry(directory, expected, cancel)?;
        let url = self.file(directory, &expected.name)?;
        self.receive_file(&url, output, TransferMode::Binary, size, cancel, |update| {
            let update = if let Some(update) = update {
                update
            } else {
                super::DownloadProgress {
                    received: output.metadata()?.len(),
                    total: size,
                    phase: super::DownloadPhase::Receiving,
                }
            };
            progress(update);
            Ok(())
        })?;
        progress(super::DownloadProgress {
            received: output.metadata()?.len(),
            total: size,
            phase: super::DownloadPhase::Verifying,
        });
        if let Some(size) = size
            && output.metadata()?.len() != size
        {
            return Err(io::Error::other(
                "Die heruntergeladene Größe weicht vom FTP-Vergleich ab.",
            ));
        }
        self.verify_sync_entry(directory, expected, cancel)
    }

    pub fn verify_sync_entry(
        &self,
        directory: &Url,
        expected: &Entry,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        expect_entry(
            &self.list_sync(directory, cancel)?,
            &expected.name,
            Some(expected),
        )
    }

    pub fn verify_sync_absent(
        &self,
        root: &Url,
        relative: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        if self.sync_entry_at(root, relative, cancel)?.is_some() {
            Err(io::Error::other(
                "Der Servereintrag ist inzwischen vorhanden.",
            ))
        } else {
            Ok(())
        }
    }

    pub fn sync_entry_at(
        &self,
        root: &Url,
        relative: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<Option<Entry>> {
        let mut directory = root.clone();
        let mut parts = relative.components().peekable();
        if parts.peek().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Serverpfad fehlt.",
            ));
        }
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Ungültiger Serverpfad.",
                ));
            };
            let name = name
                .to_str()
                .ok_or_else(|| io::Error::other("Serverpfade benötigen Unicode."))?;
            let listing = self.list_sync(&directory, cancel)?;
            let Some(entry) = find_entry(&listing, name)? else {
                return Ok(None);
            };
            if parts.peek().is_none() {
                return Ok(Some(entry.clone()));
            }
            if entry.directory != Some(true) {
                return Err(io::Error::other(
                    "Der Servereintrag ist inzwischen vorhanden.",
                ));
            }
            directory = self.relative_directory(&directory, Path::new(&entry.name))?;
        }
        Ok(None)
    }

    pub fn sync_checksum_method(
        &self,
        directory: &Url,
        cancel: &AtomicBool,
    ) -> io::Result<Option<SyncChecksum>> {
        self.sync_checksum_method_for(directory, None, cancel)
    }

    pub(super) fn sync_checksum_method_for(
        &self,
        directory: &Url,
        algorithm: Option<&str>,
        cancel: &AtomicBool,
    ) -> io::Result<Option<SyncChecksum>> {
        if !self.security().is_ftp() {
            return Ok(None);
        }
        Ok(self
            .checksum_replies(directory, &["FEAT"], cancel)?
            .as_deref()
            .and_then(|replies| checksum_method(replies, algorithm)))
    }

    pub fn sync_checksum(
        &self,
        directory: &Url,
        expected: &Entry,
        method: SyncChecksum,
        cancel: &AtomicBool,
    ) -> io::Result<Option<(&'static str, String)>> {
        if check_quote_name(&expected.name).is_err() || expected.directory != Some(false) {
            return Ok(None);
        }
        self.verify_sync_entry(directory, expected, cancel)?;
        let command = format!("+{} {}", method.command, expected.name);
        let opts = format!("+OPTS HASH {}", method.algorithm);
        let mut commands = vec!["+TYPE I"];
        if method.command == "HASH" {
            commands.push(&opts);
        }
        commands.push(&command);
        let Some(replies) = self.checksum_replies(directory, &commands, cancel)? else {
            return Ok(None);
        };
        let Some(digest) = checksum_reply(&replies, method, &expected.name, expected.size) else {
            return Ok(None);
        };
        self.verify_sync_entry(directory, expected, cancel)?;
        Ok(Some((method.algorithm, digest.to_ascii_lowercase())))
    }

    fn checksum_replies(
        &self,
        directory: &Url,
        commands: &[&str],
        cancel: &AtomicBool,
    ) -> io::Result<Option<Vec<u8>>> {
        let mut arguments = vec!["--head", "--dump-header", "-", "--max-time", "20"];
        for command in commands {
            arguments.extend(["--quote", command]);
        }
        match run(self.command(directory)?, &arguments, None, cancel) {
            Ok(output) => Ok(Some(
                self.connection
                    .options
                    .encoding
                    .decode(&output)
                    .0
                    .as_bytes()
                    .to_vec(),
            )),
            Err(error) if error.kind() != io::ErrorKind::Interrupted => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn create_sync_directory(
        &self,
        parent: &Url,
        name: &str,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let _navigation = self.navigation_mutation();
        self.check_write_name(name)?;
        if let Some(view) = &self.winscp_crypto {
            return view.create(self, parent, name, cancel);
        }
        expect_entry(&self.list_sync(parent, cancel)?, name, None)?;
        let url = self.file(parent, name)?;
        match self.security() {
            Security::Sftp => self.sftp_create(&url, cancel)?,
            Security::Scp => self.scp_mkdir(&url, cancel)?,
            Security::WebDav => self.webdav_mkdir(&url, cancel)?,
            Security::S3 => self.s3_mkdir(url, cancel)?,
            _ => self.quote_in_directory(parent, &[&format!("+MKD {name}")], cancel)?,
        }
        let listing = self.list_sync(parent, cancel)?;
        if !find_entry(&listing, name)?
            .is_some_and(|entry| entry.name == name && entry.directory == Some(true))
        {
            return Err(io::Error::other(
                "Der Server hat den angelegten Ordner nicht bestätigt.",
            ));
        }
        Ok(())
    }

    pub fn rename_sync_entry(
        &self,
        parent: &Url,
        before: &Entry,
        name: &str,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let _navigation = self.navigation_mutation();
        self.check_write_name(name)?;
        if let Some(view) = &self.winscp_crypto {
            return view.rename(self, parent, before, name, cancel);
        }
        if before.name == name {
            return Ok(());
        }
        let listing = self.list_sync(parent, cancel)?;
        expect_entry(&listing, &before.name, Some(before))?;
        if before.name.to_lowercase() != name.to_lowercase() {
            expect_entry(&listing, name, None)?;
        }
        if self.security() == Security::S3 {
            return self.s3_rename(parent, before, name, cancel);
        }
        if self.security() == Security::WebDav {
            let destination = if before.directory == Some(true) {
                self.relative_directory(parent, Path::new(name))?
            } else {
                self.file(parent, name)?
            };
            self.webdav_move(
                &self.entry_url(parent, before)?,
                &destination,
                Some(before),
                None,
                cancel,
            )?;
            return Ok(());
        }
        self.rename_in_directory(parent, &before.name, name, cancel)?;
        self.verify_published(parent, before, name, cancel)
            .map(|_| ())
    }

    pub fn delete_sync_entry(
        &self,
        parent: &Url,
        before: &Entry,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let _navigation = self.navigation_mutation();
        self.check_write_name(&before.name)?;
        if let Some(view) = &self.winscp_crypto {
            return view.delete(self, parent, before, cancel);
        }
        let listing = self.list_sync(parent, cancel)?;
        let verb = if before.directory == Some(true) {
            let current = find_entry(&listing, &before.name)?;
            // A prefix without a marker disappears when its last object is deleted.
            if self.security() == Security::S3 && parent.path() != "/" && current.is_none() {
                return Ok(());
            }
            let unchanged = current.is_some_and(|entry| {
                entry.name == before.name
                    && entry.directory == Some(true)
                    && entry.unique == before.unique
            });
            if !unchanged {
                return Err(io::Error::other(format!(
                    "Der FTP-Ordner „{}“ hat sich geändert.",
                    before.name
                )));
            }
            "RMD"
        } else {
            expect_entry(&listing, &before.name, Some(before))?;
            if before.symlink {
                return self.remove_remote_link(parent, &before.name, cancel);
            }
            "DELE"
        };
        match self.security() {
            Security::S3 => self.s3_remove(self.file(parent, &before.name)?, before, cancel),
            Security::WebDav => {
                self.webdav_delete_entry(&self.entry_url(parent, before)?, before, cancel)
            }
            _ => self.remove_in_directory(parent, &before.name, verb == "RMD", cancel),
        }
    }

    pub fn set_unix_permissions(
        &self,
        parent: &Url,
        before: &Entry,
        permissions: u16,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        self.set_unix_metadata(
            parent,
            before,
            UnixMetadata {
                mode: Some(permissions),
                ..Default::default()
            },
            cancel,
        )
    }

    pub fn unix_metadata(
        &self,
        parent: &Url,
        entry: &Entry,
        cancel: &AtomicBool,
    ) -> io::Result<UnixMetadata> {
        if let Some(view) = &self.winscp_crypto {
            return view.with_entry(self, parent, entry, cancel, |raw, wire, entry| {
                raw.unix_metadata(wire, entry, cancel)
            });
        }
        let target = self.file(parent, &entry.name)?;
        match self.security() {
            Security::Sftp => self.sftp_unix_metadata(&target, cancel),
            Security::Scp => self.scp_unix_metadata(&target, cancel),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Der Server stellt hier keine Unix-Rechte bereit.",
            )),
        }
    }

    pub fn set_unix_metadata(
        &self,
        parent: &Url,
        before: &Entry,
        edit: UnixMetadata,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let _navigation = self.navigation_mutation();
        if let Some(view) = &self.winscp_crypto {
            return view.with_entry(self, parent, before, cancel, |raw, wire, entry| {
                raw.set_unix_metadata(wire, entry, edit, cancel)
            });
        }
        edit.validate(self.security())?;
        if before.directory.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Server-Rechte lassen sich nur für reguläre Dateien und Ordner ändern.",
            ));
        }
        if self.security() == Security::Sftp {
            return self.sftp_set_unix_metadata(
                &self.file(parent, &before.name)?,
                before,
                edit,
                cancel,
            );
        }
        self.verify_sync_entry(parent, before, cancel)?;
        match self.security() {
            Security::Scp => {
                self.scp_set_unix_metadata(&self.file(parent, &before.name)?, before, edit, cancel)
            }
            _ => {
                check_quote_name(&before.name)?;
                let mode = edit.mode.expect("FTP permissions validated");
                self.quote_in_directory(
                    parent,
                    &[&format!("+SITE CHMOD {mode:03o} {}", before.name)],
                    cancel,
                )
            }
        }
    }

    pub fn upload_sync(
        &self,
        parent: &Url,
        upload: SyncUpload<'_>,
        verify_source: impl FnOnce() -> io::Result<()>,
        cancel: &AtomicBool,
    ) -> io::Result<Entry> {
        let _navigation = self.navigation_mutation();
        if let Some(view) = &self.winscp_crypto {
            return view.upload(self, parent, upload, verify_source, cancel);
        }
        self.upload_sync_inner(parent, upload, verify_source, cancel)
    }

    pub(super) fn upload_sync_inner(
        &self,
        parent: &Url,
        upload: SyncUpload<'_>,
        verify_source: impl FnOnce() -> io::Result<()>,
        cancel: &AtomicBool,
    ) -> io::Result<Entry> {
        let publication = Publication {
            name: upload.name,
            expected: upload.expected,
            size: upload.size,
            modified_utc: upload.modified_utc,
        };
        self.validate_publication(publication)?;
        if matches!(self.security(), Security::WebDav | Security::S3) {
            expect_entry(
                &self.list_sync(parent, cancel)?,
                upload.name,
                upload.expected,
            )?;
            if self.security() == Security::WebDav {
                self.webdav_upload(
                    parent,
                    upload.source,
                    upload.name,
                    upload.expected,
                    verify_source,
                    cancel,
                )?;
            } else {
                self.s3_upload(
                    &self.file(parent, upload.name)?,
                    upload.source,
                    upload.expected,
                    verify_source,
                    cancel,
                )?;
            }
            return self
                .list_sync(parent, cancel)?
                .entries
                .into_iter()
                .find(|entry| {
                    entry.name == upload.name
                        && entry.directory == Some(false)
                        && entry.size == Some(upload.size)
                })
                .ok_or_else(|| {
                    io::Error::other("Der Server hat die veröffentlichte Datei nicht bestätigt.")
                });
        }
        let reservation = tempfile::Builder::new()
            .prefix("arco-upload-")
            .suffix(".part")
            .tempfile()?;
        let temporary = reservation
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("Ungültiger temporärer FTP-Dateiname."))?;
        let listing = self.list_sync(parent, cancel)?;
        expect_entry(&listing, upload.name, upload.expected)?;
        expect_entry(&listing, temporary, None)?;
        let mut temporary_created = self.security().is_ftp();
        let result = (|| {
            if self.is_sftp() {
                self.send_sftp_file(
                    &self.file(parent, temporary)?,
                    upload.source,
                    cancel,
                    &mut temporary_created,
                )?;
            } else if self.security() == Security::Scp {
                // The sync plan controls the timestamp of the staged file below.
                let mut settings = self.transfer_settings().clone();
                settings.preserve_time = Some(false);
                self.with_transfer_snapshot(settings).scp_upload(
                    parent,
                    upload.source,
                    temporary,
                    cancel,
                    |_| {},
                )?;
                temporary_created = true;
            } else {
                self.send_file(
                    &self.file(parent, temporary)?,
                    upload.source,
                    TransferMode::Binary,
                    cancel,
                )?;
            }
            verify_source()?;
            self.publish_sync_stage(parent, temporary, publication, cancel)
        })();
        result.map_err(|error| {
            if !temporary_created {
                return error;
            }
            let cleanup = AtomicBool::new(false);
            let removed = self.list_sync(parent, &cleanup).and_then(|listing| {
                match find_entry(&listing, temporary)? {
                    None => Ok(()),
                    Some(entry) if entry.name == temporary && entry.directory == Some(false) => {
                        self.remove_in_directory(parent, temporary, false, &cleanup)
                    }
                    _ => Err(io::Error::other(
                        "Die temporäre Datei ist nicht mehr eindeutig.",
                    )),
                }
            });
            if removed.is_err() {
                return io::Error::other(format!(
                    "{error}. Prüfe den Server auf die temporäre Datei „{temporary}“."
                ));
            }
            error
        })
    }

    pub(super) fn publish_sync_stage(
        &self,
        parent: &Url,
        temporary: &str,
        publication: Publication<'_>,
        cancel: &AtomicBool,
    ) -> io::Result<Entry> {
        if let Some(time) = publication.modified_utc {
            let result = if self.is_sftp() {
                self.sftp_set_metadata(&self.file(parent, temporary)?, None, Some(time), cancel)
            } else if self.security() == Security::Scp {
                self.scp_metadata(&self.file(parent, temporary)?, None, Some(time), cancel)
            } else {
                self.quote_in_directory(parent, &[&format!("+MFMT {time} {temporary}")], cancel)
            };
            match result {
                Err(error) if error.kind() == io::ErrorKind::Unsupported => (),
                result => result?,
            }
        }
        let listing = self.list_sync(parent, cancel)?;
        expect_entry(&listing, publication.name, publication.expected)?;
        let staged = find_entry(&listing, temporary)?
            .filter(|entry| {
                entry.name == temporary
                    && entry.directory == Some(false)
                    && entry.size == Some(publication.size)
            })
            .ok_or_else(|| {
                io::Error::other("Der Server hat die Größe der temporären Datei nicht bestätigt.")
            })?;
        if let Some(previous) = publication.expected
            && self.connection.recycle_overwrites
            && !self.in_recycle_directory(parent)
        {
            return self.replace_recycling_previous(parent, staged, previous, cancel);
        }
        let renamed = self.rename_in_directory(parent, temporary, publication.name, cancel);
        match (renamed, publication.expected) {
            (Err(error), Some(previous))
                if error.kind() == io::ErrorKind::Unsupported
                    || (self.security().is_ssh()
                        && error.kind() == io::ErrorKind::AlreadyExists) =>
            {
                self.replace_with_backup(parent, staged, previous, cancel)
            }
            (Ok(()), _) => self.verify_published(parent, staged, publication.name, cancel),
            (Err(error), _) => Err(error),
        }
    }

    pub(super) fn validate_publication(&self, publication: Publication<'_>) -> io::Result<()> {
        self.check_write_name(publication.name)?;
        if publication.modified_utc.is_some_and(|value| {
            value.len() != 14 || !value.bytes().all(|byte| byte.is_ascii_digit())
        }) {
            return Err(io::Error::other("Ungültiger UTC-Zeitstempel für FTP."));
        }
        Ok(())
    }

    fn replace_with_backup(
        &self,
        parent: &Url,
        staged: &Entry,
        previous: &Entry,
        cancel: &AtomicBool,
    ) -> io::Result<Entry> {
        let mut backup = previous.clone();
        backup.name = format!("{}.backup", staged.name);
        let listing = self.list_sync(parent, cancel)?;
        expect_entry(&listing, &previous.name, Some(previous))?;
        expect_entry(&listing, &backup.name, None)?;
        expect_entry(&listing, &staged.name, Some(staged))?;
        check_cancel(cancel)?;
        let moved = self.rename_in_directory(parent, &previous.name, &backup.name, cancel);
        let result = moved.and_then(|()| {
            let listing = self.list_sync(parent, cancel)?;
            expect_entry(&listing, &backup.name, Some(&backup))?;
            expect_entry(&listing, &previous.name, None)?;
            expect_entry(&listing, &staged.name, Some(staged))?;
            self.rename_in_directory(parent, &staged.name, &previous.name, cancel)?;
            self.verify_published(parent, staged, &previous.name, cancel)
        });
        let cleanup = AtomicBool::new(false);
        let published = result.map_err(|error| {
            if self
                .restore_backup(parent, previous, &backup, &cleanup)
                .is_err()
            {
                return io::Error::other(format!(
                    "{error}. Die Wiederherstellung von „{}“ konnte nicht bestätigt werden.",
                    backup.name
                ));
            }
            error
        })?;
        let removed = self
            .verify_sync_entry(parent, &backup, &cleanup)
            .and_then(|()| self.remove_in_directory(parent, &backup.name, false, &cleanup));
        if let Err(error) = removed {
            return Err(io::Error::other(format!(
                "„{}“ wurde aktualisiert. Die alte Version „{}“ konnte nicht entfernt werden. {error}",
                previous.name, backup.name
            )));
        }
        Ok(published)
    }

    fn restore_backup(
        &self,
        parent: &Url,
        previous: &Entry,
        backup: &Entry,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let listing = self.list_sync(parent, cancel)?;
        let current = find_entry(&listing, &previous.name)?;
        let saved = find_entry(&listing, &backup.name)?;
        match (current, saved) {
            (Some(current), None) if current == previous => Ok(()),
            (None, Some(saved)) if saved == backup => {
                self.rename_in_directory(parent, &backup.name, &previous.name, cancel)
            }
            _ => Err(io::Error::other(
                "Der Zielordner hat sich während der Wiederherstellung geändert.",
            )),
        }
    }

    pub(super) fn rename_in_directory(
        &self,
        parent: &Url,
        from: &str,
        to: &str,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        self.check_write_name(from)?;
        self.check_write_name(to)?;
        if self.is_sftp() {
            return self.sftp_rename(&self.file(parent, from)?, &self.file(parent, to)?, cancel);
        }
        if self.security() == Security::Scp {
            return self.scp_rename(&self.file(parent, from)?, &self.file(parent, to)?, cancel);
        }
        self.quote_in_directory(
            parent,
            &[&format!("+RNFR {from}"), &format!("+RNTO {to}")],
            cancel,
        )
    }

    pub(super) fn check_write_name(&self, name: &str) -> io::Result<()> {
        if self.security().is_ftp() {
            check_quote_name(name)
        } else {
            check_segment(name)
        }
    }

    fn remove_in_directory(
        &self,
        parent: &Url,
        name: &str,
        directory: bool,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        if self.is_sftp() {
            return self.sftp_remove(&self.file(parent, name)?, directory, cancel);
        }
        if self.security() == Security::Scp {
            return self.scp_remove(&self.file(parent, name)?, directory, cancel);
        }
        let verb = if directory { "RMD" } else { "DELE" };
        self.quote_in_directory(parent, &[&format!("+{verb} {name}")], cancel)
    }

    fn verify_published(
        &self,
        parent: &Url,
        staged: &Entry,
        name: &str,
        cancel: &AtomicBool,
    ) -> io::Result<Entry> {
        let mut published = staged.clone();
        published.name = name.to_owned();
        self.verify_sync_entry(parent, &published, cancel)
            .map_err(|error| {
                io::Error::other(format!(
                    "Die FTP-Veröffentlichung von „{name}“ konnte nicht bestätigt werden. {error}"
                ))
            })?;
        Ok(published)
    }

    fn quote_in_directory(
        &self,
        directory: &Url,
        commands: &[&str],
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let mut arguments = vec!["--head", "--max-time", "20"];
        for command in commands {
            arguments.extend(["--quote", command]);
        }
        run(self.command(directory)?, &arguments, None, cancel).map(|_| ())
    }
}

fn checksum_method(replies: &[u8], requested: Option<&str>) -> Option<SyncChecksum> {
    let replies = String::from_utf8_lossy(replies);
    let mut lines = replies.lines();
    lines.by_ref().find(|line| line.starts_with("211-"))?;
    let features: Vec<_> = lines
        .take_while(|line| !line.starts_with("211 "))
        .filter_map(|line| line.strip_prefix(' ').map(str::trim_start))
        .filter_map(|line| {
            let mut fields = line.splitn(2, char::is_whitespace);
            Some((fields.next()?, fields.next().unwrap_or("").trim()))
        })
        .collect();
    let hash = features
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("HASH"))
        .flat_map(|(_, algorithms)| algorithms.split(';'));
    let advertised: Vec<_> = hash.map(|name| name.trim().trim_end_matches('*')).collect();
    for (algorithm, hex_len) in [
        ("SHA-512", 128),
        ("SHA-384", 96),
        ("SHA-256", 64),
        ("SHA-224", 56),
        ("SHA-1", 40),
        ("MD5", 32),
        ("CRC32", 8),
    ] {
        if requested.is_none_or(|requested| requested == algorithm)
            && advertised
                .iter()
                .any(|name| name.eq_ignore_ascii_case(algorithm))
        {
            return Some(SyncChecksum {
                command: "HASH",
                algorithm,
                hex_len,
            });
        }
    }
    for (command, algorithm, hex_len) in [
        ("XSHA1", "SHA-1", 40),
        ("XMD5", "MD5", 32),
        ("MD5", "MD5", 32),
        ("XCRC", "CRC32", 8),
    ] {
        if requested.is_none_or(|requested| requested == algorithm)
            && features
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(command))
        {
            return Some(SyncChecksum {
                command,
                algorithm,
                hex_len,
            });
        }
    }
    None
}

fn checksum_reply(
    replies: &[u8],
    method: SyncChecksum,
    name: &str,
    size: Option<u64>,
) -> Option<String> {
    let replies = String::from_utf8_lossy(replies);
    let mut multiline = None;
    let mut digest = None;
    for line in replies.lines() {
        let Some((code, payload)) = line.split_at_checked(3) else {
            continue;
        };
        if let Some(start) = multiline {
            if code == start && payload.starts_with(' ') {
                multiline = None;
            } else {
                continue;
            }
        }
        if !code.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if payload.starts_with('-') {
            multiline = Some(code);
            continue;
        }
        let Some(payload) = payload.strip_prefix(' ') else {
            continue;
        };
        let parsed = if method.command == "HASH" {
            if code != "213" {
                continue;
            }
            (|| {
                let (algorithm, rest) = payload.split_once(' ')?;
                let (first, rest) = rest.split_once(' ')?;
                let (hash, path) = if let Some((start, end)) = first.split_once('-') {
                    if start.is_empty()
                        || end.is_empty()
                        || !start
                            .bytes()
                            .chain(end.bytes())
                            .all(|ch| ch.is_ascii_digit())
                    {
                        return None;
                    }
                    let start = start.parse::<u64>().ok()?;
                    let end = end.parse::<u64>().ok()?;
                    if start != 0 || end != size?.saturating_sub(1) {
                        return None;
                    }
                    rest.split_once(' ')?
                } else {
                    (first, rest)
                };
                (algorithm.eq_ignore_ascii_case(method.algorithm) && checksum_name(path, name))
                    .then_some(hash)
            })()
        } else {
            if !matches!(code, "213" | "250" | "251") {
                continue;
            }
            let (first, rest) = payload.split_once(' ').unwrap_or((payload, ""));
            if rest.is_empty() || checksum_name(rest, name) {
                Some(first)
            } else {
                payload
                    .rsplit_once(' ')
                    .and_then(|(path, hash)| checksum_name(path, name).then_some(hash))
            }
        };
        if let Some(hash) = parsed.filter(|hash| {
            hash.len() == method.hex_len && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            if digest.replace(hash).is_some() {
                return None;
            }
        }
    }
    digest.map(str::to_owned)
}

fn checksum_name(path: &str, expected: &str) -> bool {
    path == expected
        || path
            .strip_prefix('"')
            .and_then(|path| path.strip_suffix('"'))
            == Some(expected)
}

fn check_quote_name(name: &str) -> io::Result<()> {
    check_segment(name)?;
    if name.trim() != name {
        return Err(io::Error::other(
            "FTP-Schreibbefehle benötigen Namen ohne führende oder abschließende Leerzeichen.",
        ));
    }
    Ok(())
}

pub(super) fn find_entry<'a>(listing: &'a Listing, name: &str) -> io::Result<Option<&'a Entry>> {
    let name = name.to_lowercase();
    let mut matches = listing
        .entries
        .iter()
        .filter(|entry| entry.name.to_lowercase() == name);
    let first = matches.next();
    if matches.next().is_some() {
        return Err(io::Error::other(
            "Mehrdeutige Groß- und Kleinschreibung im FTP-Ordner.",
        ));
    }
    Ok(first)
}

pub(super) fn expect_entry(
    listing: &Listing,
    name: &str,
    expected: Option<&Entry>,
) -> io::Result<()> {
    if find_entry(listing, name)? == expected {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "Der FTP-Eintrag „{name}“ hat sich seit dem Vergleich geändert."
        )))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::ftp::{Connection, Security};
    use std::fs;

    #[test]
    fn ftp_checksum_negotiation_validates_algorithm_digest_and_filename() {
        let method = checksum_method(
            b"220 Ready\r\n211-Features:\r\n XCRC\r\n HASH SHA-256;SHA-1*\r\n211 End\r\n",
            None,
        )
        .unwrap();
        assert_eq!(method.command, "HASH");
        assert_eq!(method.algorithm, "SHA-256");
        let hash = "a1".repeat(32);
        let name = "test file.txt";
        let reply = format!(
            "220-Welcome\r\n213 SHA-256 {hash} {name}\r\n220 Ready\r\n250 OK\r\n213 SHA-256 {hash} {name}\r\n"
        );
        assert_eq!(
            checksum_reply(reply.as_bytes(), method, name, None),
            Some(hash.clone())
        );
        assert!(checksum_reply(reply.as_bytes(), method, "other.txt", None).is_none());
        assert!(
            checksum_reply(
                format!("213 SHA-1 {hash} {name}\r\n").as_bytes(),
                method,
                name,
                None
            )
            .is_none()
        );
        let features =
            b"211-Features:\r\n XCRC filename;start;end\r\n HASH SHA-256;SHA-1*\r\n211 End\r\n";
        let legacy = checksum_method(features, Some("CRC32")).unwrap();
        assert_eq!(
            checksum_method(features, Some("SHA-1")).unwrap().algorithm,
            "SHA-1"
        );
        assert!(checksum_method(features, Some("MD5")).is_none());
        for response in [
            format!("213 SHA-256 0-5 {hash} {name}\r\n"),
            format!("213-Computing\r\n213 SHA-256 0-5 {hash} {name}\r\n"),
            format!("213 6\r\n213 SHA-256 0-5 {hash} {name}\r\n"),
        ] {
            assert_eq!(
                checksum_reply(response.as_bytes(), method, name, Some(6)),
                Some(hash.clone())
            );
        }
        for range in [
            "0-4",
            "1-5",
            "1-4",
            "5-0",
            "+0-5",
            "0-x",
            "0-18446744073709551616",
        ] {
            assert!(
                checksum_reply(
                    format!("213 SHA-256 {range} {hash} {name}\r\n").as_bytes(),
                    method,
                    name,
                    Some(6)
                )
                .is_none()
            );
        }
        assert!(
            checksum_reply(
                format!("213 SHA-256 0-5 {hash} {name}\r\n").as_bytes(),
                method,
                name,
                None
            )
            .is_none()
        );
        assert_eq!(legacy.command, "XCRC");
        assert_eq!(
            checksum_reply(b"250 OK\r\n250 A10F2245\r\n", legacy, name, None).as_deref(),
            Some("A10F2245")
        );
        assert!(checksum_reply(b"250 A10F224G\r\n", legacy, name, None).is_none());
        assert!(checksum_method(b"500 Unknown command\r\n", None).is_none());
    }

    #[test]
    #[ignore = "requires a disposable writable local FTP server"]
    fn synchronized_upload_is_published_in_the_selected_directory_and_checks_snapshots() {
        let address = std::env::var("ARCO_TEST_FTP").unwrap();
        let session = Connection::new(&address, "arco", Security::Plain)
            .unwrap()
            .authenticate("test-only")
            .unwrap();
        let cancel = AtomicBool::new(false);
        let fixture = tempfile::tempdir().unwrap();
        let local = fixture.path().join("source.txt");
        fs::write(&local, b"first").unwrap();
        let root = session.initial_directory();
        session
            .create_sync_directory(&root, "sync test", &cancel)
            .unwrap();
        let folder = session
            .relative_directory(&root, Path::new("sync test"))
            .unwrap();
        assert_eq!(session.parent_directory(&folder).unwrap(), root);
        assert_eq!(session.parent_directory(&root).unwrap(), root);
        let name = "archive # probe.txt";
        let upload = |expected, size, verify: fn() -> io::Result<()>| {
            session.upload_sync(
                &folder,
                SyncUpload {
                    source: &local,
                    name,
                    expected,
                    size,
                    modified_utc: Some("20231114000000"),
                },
                verify,
                &cancel,
            )
        };
        upload(None, 5, || Ok(())).unwrap();
        let listing = session.list_sync(&folder, &cancel).unwrap();
        let entry = find_entry(&listing, name).unwrap().unwrap();
        assert_eq!(entry.modified.as_deref(), Some("20231114000000"));
        let downloaded = tempfile::tempfile().unwrap();
        session
            .fetch_sync(&folder, entry, &downloaded, &cancel)
            .unwrap();
        assert_eq!(downloaded.metadata().unwrap().len(), 5);

        fs::write(&local, b"second version").unwrap();
        assert!(upload(Some(entry), 14, || Err(io::Error::other("changed source"))).is_err());
        let listing = session.list_sync(&folder, &cancel).unwrap();
        assert_eq!(listing.entries.as_slice(), std::slice::from_ref(entry));
        let mut backup = entry.clone();
        backup.name = "rollback backup".into();
        session
            .rename_in_directory(&folder, &entry.name, &backup.name, &cancel)
            .unwrap();
        session
            .restore_backup(&folder, entry, &backup, &cancel)
            .unwrap();
        upload(Some(entry), 14, || Ok(())).unwrap();
        assert!(
            session
                .fetch_sync(&folder, entry, &tempfile::tempfile().unwrap(), &cancel)
                .is_err()
        );
        let listing = session.list_sync(&folder, &cancel).unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].size, Some(14));
    }
}
