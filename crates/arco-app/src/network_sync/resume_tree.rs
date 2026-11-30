use super::{FtpPlan, copy_names, run_rows};
use arco_core::files::{self, TransferReport};
use arco_core::sync::{Action, Row};
use arco_core::tools::{self, Hash};
use arco_windows::ftp::{self, Session};
use std::io;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use tempfile::NamedTempFile;

impl FtpPlan {
    /// Verify completed targets before performing any new transfers in the job.
    pub fn check_resumable_tree(&self, upload: bool, cancel: &AtomicBool) -> io::Result<usize> {
        let (session, directory) = &self.endpoint;
        let mut pairs = self
            .rows
            .iter()
            .filter(|row| {
                [0, 1]
                    .into_iter()
                    .all(|side| row.info(side).is_some_and(|entry| !entry.is_dir()))
            })
            .peekable();
        if pairs.peek().is_none() {
            return Ok(0);
        }
        let method = optional_checksum(session.prepare_checksum(
            directory,
            Some(ftp::ChecksumAlgorithm::Sha256),
            cancel,
        ))?;
        let mut skipped = 0;
        for row in pairs {
            files::check_cancel(cancel)?;
            let destination = row.path(usize::from(upload));
            let remote = self.original_copy_path(1, row.path(1));
            let entry = self
                .expected
                .get(remote)
                .ok_or_else(|| io::Error::other("Die Serverdatei für die Inhaltsprüfung fehlt."))?;
            let local = self
                .local
                .checked_path(self.original_copy_path(0, row.path(0)))?;
            let before = row.metadata(0).expect("local file snapshot");
            if entry.size != Some(before.len()) {
                return Err(conflict(destination));
            }
            files::ensure_unchanged(&local, before)?;
            let parent = self.copy_remote_parent(remote)?;
            let digest = match method {
                Some(method) => optional_checksum(session.remote_checksum(
                    &parent,
                    entry,
                    method,
                    cancel,
                    |_| {},
                ))?
                .map(|(_, digest)| digest),
                None => None,
            };
            let digest = if let Some(digest) = digest {
                digest
            } else {
                let temporary = NamedTempFile::new()?;
                session.fetch_sync(&parent, entry, temporary.as_file(), cancel)?;
                tools::checksum(temporary.path(), Hash::Sha256, cancel)?
            };
            let matches = tools::checksum(&local, Hash::Sha256, cancel)? == digest;
            files::ensure_unchanged(&local, before)?;
            session.verify_sync_entry(&parent, entry, cancel)?;
            if !matches {
                return Err(conflict(destination));
            }
            skipped += 1;
        }
        Ok(skipped)
    }

    pub fn apply_resumable_tree(&self, cancel: &AtomicBool) -> TransferReport {
        let mut settings = self.endpoint.0.transfer_settings().clone();
        settings.preserve_time = Some(self.preserve_time);
        let session = self.endpoint.0.with_transfer_snapshot(settings);
        let mut ftp_uploads = session.ftp_resume_uploads();
        let mut report = TransferReport::default();
        let rows = self.rows.iter().filter(|row| {
            matches!(row.action, Action::CopyLeft | Action::CopyRight) && row.can(row.action)
        });
        run_rows(rows, &mut report, cancel, &mut |_| {}, |row| {
            let source = usize::from(row.action == Action::CopyLeft);
            if row.info(source).expect("copy source").is_dir() {
                return self.copy(row, &self.endpoint, cancel, &mut |_, _| Ok(()));
            }
            self.resume_file(row, &session, &mut ftp_uploads, cancel)
        });
        report
    }

    fn resume_file(
        &self,
        row: &Row,
        session: &Session,
        ftp_uploads: &mut ftp::FtpResumeUploads<'_>,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let local_relative = self.original_copy_path(0, row.path(0));
        let local = self.local.checked_path(local_relative)?;
        let remote = self.original_copy_path(1, row.path(1));
        let parent = self.copy_remote_parent(remote)?;
        if row.action == Action::CopyRight {
            let name = remote
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::other("FTP-Dateinamen benötigen Unicode."))?;
            let name = if self.escaped_remote_copy_names() {
                copy_names::decode_remote_name(name)?
            } else {
                name.to_owned()
            };
            let before = row.metadata(0).expect("local copy source");
            let verify_source =
                || files::ensure_unchanged(&self.local.checked_path(local_relative)?, before);
            verify_source()?;
            if session.security() == ftp::Security::S3 {
                return session.upload_s3_resuming_checked(
                    &parent,
                    &local,
                    &name,
                    cancel,
                    verify_source,
                    |_| {},
                );
            }
            if session.security().is_ftp() {
                return ftp_uploads.upload(&parent, &local, &name, cancel, verify_source);
            }
            return session.upload_sftp_resuming_checked(
                &parent,
                &local,
                &name,
                cancel,
                verify_source,
                |_| {},
            );
        }
        let expected = self
            .expected
            .get(remote)
            .ok_or_else(|| io::Error::other("Die Serverquelle zur Fortsetzung fehlt."))?;
        let verify_source_and_target = || {
            session.verify_sync_entry(&parent, expected, cancel)?;
            self.local.verify_absent(local_relative)
        };
        verify_source_and_target()?;
        session.download_resuming_checked(
            &parent,
            &expected.name,
            &local,
            cancel,
            verify_source_and_target,
            |_| {},
        )
    }
}

fn optional_checksum<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(None),
        Err(error) => Err(error),
    }
}

fn conflict(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "Vorhandene Zieldatei weicht vom Quellinhalt ab: {}",
            path.display()
        ),
    )
}
