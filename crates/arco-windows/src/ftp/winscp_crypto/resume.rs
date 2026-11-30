use super::{View, winscp_crypto};
use crate::ftp::{
    DownloadProgress, Session, Url, check_cancel, invalid_input, resume::publish_checkpoint,
    sftp::ResumeReplacement,
};
use arco_core::files;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use tempfile::NamedTempFile;

impl View {
    pub(in crate::ftp) fn download_resuming(
        &self,
        session: &Session,
        directory: &Url,
        name: &str,
        destination: &Path,
        cancel: &AtomicBool,
        before_publish: &dyn Fn() -> io::Result<()>,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> io::Result<()> {
        let raw = session.without_winscp_encryption();
        let wire = self.directory(&raw, directory, cancel)?;
        let row = self.row(&raw, &wire, name, cancel)?;
        if row.display.directory != Some(false) || row.display.symlink {
            return Err(invalid_input("Wähle eine reguläre Serverdatei."));
        }
        let check_source = || {
            if self.directory(&raw, directory, cancel)? != wire {
                return Err(invalid_input(
                    "Der verschlüsselte Serverordner wurde geändert.",
                ));
            }
            self.row(&raw, &wire, name, cancel)?.verify(&row.display)?;
            before_publish()?;
            check_cancel(cancel)
        };
        let parent = destination
            .parent()
            .ok_or_else(|| invalid_input("Der lokale Zielordner fehlt."))?;
        raw.download_resuming_inner(
            &wire,
            &row.wire.name,
            destination,
            cancel,
            row.encrypted,
            &mut |update| {
                progress(if row.encrypted {
                    plaintext_progress(update, row.display.size.unwrap_or_default())
                } else {
                    update
                })
            },
            &|checkpoint| {
                if !row.encrypted {
                    check_source()?;
                    return publish_checkpoint(checkpoint, destination);
                }
                let expected = files::regular_metadata(checkpoint)?;
                if !expected.is_file() || Some(expected.len()) != row.wire.size {
                    return Err(invalid_input(
                        "Die verschlüsselte Teildatei hat sich geändert.",
                    ));
                }
                let ciphertext = File::open(checkpoint)?;
                let mut plain = NamedTempFile::new_in(parent)?;
                let size = self.key.decrypt_file(ciphertext, &mut plain, cancel)?;
                if Some(size) != row.display.size {
                    return Err(invalid_input(
                        "Die entschlüsselte Dateigröße weicht vom Servereintrag ab.",
                    ));
                }
                if session.preserve_transfer_time(false) {
                    plain.as_file().set_modified(expected.modified()?)?;
                }
                files::ensure_unchanged(checkpoint, &expected)?;
                plain.as_file().sync_all()?;
                check_source()?;
                plain
                    .persist_noclobber(destination)
                    .map_err(|error| error.error)?;
                let _ = fs::remove_file(checkpoint);
                Ok(())
            },
        )
    }

    pub(in crate::ftp) fn upload_resuming(
        &self,
        session: &Session,
        directory: &Url,
        source: &Path,
        name: &str,
        overwrite: bool,
        cancel: &AtomicBool,
        before_publish: &dyn Fn() -> io::Result<()>,
        progress: &mut impl FnMut(DownloadProgress),
    ) -> io::Result<()> {
        let _guard = self.lock(cancel)?;
        let raw = self.raw_session(session);
        let wire = self.directory(&raw, directory, cancel)?;
        let lookup = || {
            Ok::<_, io::Error>(
                self.rows(&raw, &wire, true, cancel)?
                    .remove(&name.to_lowercase()),
            )
        };
        let previous = match (overwrite, lookup()?) {
            (false, None) => None,
            (true, Some(row))
                if row.display.name == name
                    && row.display.directory == Some(false)
                    && !row.display.symlink =>
            {
                if raw.connection.recycle_overwrites {
                    self.check_trash_root(&raw, cancel)?;
                }
                Some(row)
            }
            (true, _) => {
                return Err(invalid_input(
                    "Fortsetzbares Überschreiben benötigt eine vorhandene reguläre Zieldatei.",
                ));
            }
            (false, Some(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Der Zielname ist bereits vorhanden.",
                ));
            }
        };
        let previous_digest = previous
            .as_ref()
            .map(|row| raw.sftp_sha256(&wire, &row.wire, cancel, |_| {}))
            .transpose()?;
        let check_destination = || {
            if self.directory(&raw, directory, cancel)? != wire {
                return Err(invalid_input(
                    "Der verschlüsselte Serverordner wurde geändert.",
                ));
            }
            if lookup()?.as_ref().map(|row| &row.display)
                != previous.as_ref().map(|row| &row.display)
            {
                return Err(io::Error::other(
                    "Das Ziel im verschlüsselten Serverordner wurde geändert.",
                ));
            }
            if let Some((row, digest)) = previous.as_ref().zip(previous_digest.as_ref())
                && raw.sftp_sha256(&wire, &row.wire, cancel, |_| {})? != *digest
            {
                return Err(io::Error::other(
                    "Der Inhalt der vorhandenen Serverdatei wurde geändert.",
                ));
            }
            Ok(())
        };
        let before = files::regular_metadata(source)?;
        if !before.is_file() {
            return Err(invalid_input("Wähle eine reguläre lokale Datei."));
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1);
        }
        let mut input = options.open(source)?;
        let encrypted = previous.as_ref().is_none_or(|row| row.encrypted);
        let mut staged = encrypted.then(NamedTempFile::new).transpose()?;
        let mut sink = io::sink();
        let output: &mut dyn Write = match &mut staged {
            Some(file) => file,
            None => &mut sink,
        };
        let fingerprint = raw.sftp_fingerprint()?;
        let (encoded, size) = self.key.prepare_resumable_upload(
            name,
            &[
                wire.as_str().as_bytes(),
                raw.username().as_bytes(),
                fingerprint.as_bytes(),
            ],
            &mut input,
            output,
            cancel,
        )?;
        if size != before.len() {
            return Err(invalid_input("Die lokale Uploadquelle hat sich geändert."));
        }
        let staged = staged
            .map(|mut file| {
                file.as_file_mut().flush()?;
                file.as_file().set_modified(before.modified()?)?;
                Ok::<_, io::Error>(file.into_temp_path())
            })
            .transpose()?;
        let actual_name = previous
            .as_ref()
            .map_or(encoded.as_str(), |row| row.wire.name.as_str());
        let replacement = previous
            .as_ref()
            .zip(previous_digest.as_ref())
            .map(|(row, digest)| ResumeReplacement {
                previous: &row.wire,
                operation: &encoded,
                revision: self.key.overwrite_revision(
                    &row.wire.name,
                    row.wire.modified.as_deref().unwrap_or_default(),
                    digest,
                ),
            });
        raw.upload_sftp_resuming_inner(
            &wire,
            staged.as_deref().unwrap_or(source),
            actual_name,
            replacement,
            cancel,
            &|| {
                files::ensure_unchanged(source, &before)?;
                check_destination()?;
                before_publish()
            },
            &mut |update| {
                progress(if encrypted {
                    plaintext_progress(update, size)
                } else {
                    update
                })
            },
        )
    }
}

fn plaintext_progress(update: DownloadProgress, size: u64) -> DownloadProgress {
    DownloadProgress {
        received: update
            .received
            .saturating_sub(winscp_crypto::OVERHEAD)
            .min(size),
        total: update.total.map(|_| size),
        phase: update.phase,
    }
}
