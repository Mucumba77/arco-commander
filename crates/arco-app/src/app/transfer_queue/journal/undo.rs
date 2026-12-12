//! Session-only rollback. Never merge into a reused original name.
use super::*;
use std::collections::BTreeMap;

struct Stamp {
    metadata: Metadata,
    digest: Option<String>,
}
type Manifest = BTreeMap<PathBuf, Stamp>;

#[derive(Clone)]
pub(crate) struct Receipt {
    pub(super) old: PathBuf,
    pub(super) new: PathBuf,
    pub(super) moved: bool,
    entries: Arc<Manifest>,
}

fn inspect(
    root: &Path,
    cancel: &AtomicBool,
    expected: Option<&Manifest>,
    same_object: bool,
) -> io::Result<Manifest> {
    let mut pending = vec![PathBuf::new()];
    let mut entries = Manifest::new();
    while let Some(relative) = pending.pop() {
        files::check_cancel(cancel)?;
        let path = if relative.as_os_str().is_empty() {
            root.to_owned()
        } else {
            root.join(&relative)
        };
        let before = files::regular_metadata(&path)?;
        let previous = expected
            .map(|map| {
                map.get(&relative).ok_or_else(|| {
                    io::Error::other(format!("Neuer Eintrag: {}", display_path(&path)))
                })
            })
            .transpose()?;
        if let Some(stamp) = previous {
            if same_object {
                files::ensure_unchanged(&path, &stamp.metadata)?;
            }
            if stamp.metadata.is_file() != before.is_file() {
                return Err(io::Error::other("Eintragstyp geändert."));
            }
        }
        let digest = if before.is_dir() {
            for child in fs::read_dir(&path)? {
                files::check_cancel(cancel)?;
                pending.push(relative.join(child?.file_name()));
            }
            None
        } else {
            Some(tools::checksum(&path, tools::Hash::Blake3, cancel)?)
        };
        files::ensure_unchanged(&path, &before)?;
        if previous.is_some_and(|stamp| stamp.digest != digest) {
            return Err(io::Error::other(format!(
                "Inhalt geändert: {}",
                display_path(&path)
            )));
        }
        entries.insert(
            relative,
            Stamp {
                metadata: before,
                digest,
            },
        );
    }
    if expected.is_some_and(|e| e.len() != entries.len()) {
        return Err(io::Error::other("Einträge fehlen."));
    }
    // Recheck every ancestor after reading children. Never follow a junction.
    for (rel, stamp) in &entries {
        files::check_cancel(cancel)?;
        let path = if rel.as_os_str().is_empty() {
            root.to_owned()
        } else {
            root.join(rel)
        };
        files::ensure_unchanged(&path, &stamp.metadata)?;
    }
    Ok(entries)
}

pub(in crate::app::transfer_queue) fn receipt(
    from: &Path,
    to: &Path,
    moved: bool,
    cancel: &AtomicBool,
) -> io::Result<Receipt> {
    let entries = Arc::new(inspect(to, cancel, None, true)?);
    Ok(Receipt {
        old: from.to_owned(),
        new: to.to_owned(),
        moved,
        entries,
    })
}

impl Receipt {
    pub(super) fn summary(&self) -> String {
        let files = self.entries.values().filter(|s| s.digest.is_some()).count();
        format!("{} Dateien · {} Ordner", files, self.entries.len() - files)
    }
    fn check(&self, cancel: &AtomicBool) -> io::Result<()> {
        if self.moved {
            match fs::symlink_metadata(&self.old) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("Ursprung belegt: {}", display_path(&self.old)),
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
            files::regular_metadata(
                self.old
                    .parent()
                    .ok_or_else(|| io::Error::other("Ursprungsordner fehlt."))?,
            )?;
        }
        inspect(&self.new, cancel, Some(&self.entries), true).map(drop)
    }
    fn restore_copy(&self, cancel: &AtomicBool) -> io::Result<()> {
        let parent = self
            .old
            .parent()
            .ok_or_else(|| io::Error::other("Ursprungsordner fehlt."))?;
        let temp = tempfile::Builder::new()
            .prefix(".arco-undo-")
            .tempdir_in(parent)?;
        let report = files::transfer(
            std::slice::from_ref(&self.new),
            temp.path(),
            Transfer::Copy,
            files::TransferPolicy {
                verify: true,
                ntfs: files::NtfsCopyOptions {
                    streams: true,
                    hardlinks: true,
                    creation_time: true,
                    ..Default::default()
                },
                ..Conflict::Fail.into()
            },
            cancel,
            None,
            |_| {},
        )?;
        files::check_cancel(cancel)?;
        if report.completed != 1 || !report.errors.is_empty() {
            return Err(io::Error::other(format!(
                "Rückkopie fehlgeschlagen: {}",
                report.errors.join("\n")
            )));
        }
        let ready = temp.path().join(self.new.file_name().unwrap());
        inspect(&ready, cancel, Some(&self.entries), false)?;
        self.check(cancel)?;
        files::check_cancel(cancel)?;
        arco_windows::rename_noreplace(&ready, &self.old)?;
        // Once published, never remove the recovered original on a later error.
        inspect(&self.new, cancel, Some(&self.entries), true)?;
        arco_windows::recycle(&self.new).map_err(|e| {
            io::Error::other(format!(
                "Ursprung wiederhergestellt, zweite Kopie behalten: {e}"
            ))
        })
    }
    fn apply(&self, cancel: &AtomicBool) -> io::Result<()> {
        self.check(cancel)?;
        files::check_cancel(cancel)?;
        if !self.moved {
            return arco_windows::recycle(&self.new);
        }
        match arco_windows::rename_noreplace(&self.new, &self.old) {
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => self.restore_copy(cancel),
            result => result,
        }
    }
}

pub(super) fn run(mut batch: Vec<Receipt>, job: &JobContext) -> Outcome {
    let mut report = TransferReport::default();
    let mut step = 0;
    let total = batch.len() * 2;
    let result = (|| -> io::Result<()> {
        for receipt in &batch {
            job.entry_progress(display_path(&receipt.new), step, total, "Inhalte prüfen");
            receipt.check(&job.cancel)?;
            step += 1;
        }
        while let Some(receipt) = batch.last() {
            job.entry_progress(
                display_path(&receipt.new),
                step,
                total,
                "Übertragung rückgängig machen",
            );
            receipt.apply(&job.cancel)?;
            batch.pop();
            report.completed += 1;
            step += 1;
        }
        Ok(())
    })();
    if let Err(e) = result {
        if e.kind() == io::ErrorKind::Interrupted {
            report.cancelled = true;
        } else {
            report.errors.push(e.to_string());
        }
    }
    Outcome::UndoResult(batch, report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tree_checks_membership_and_content_and_never_merges() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        fs::create_dir_all(new.join("child/empty")).unwrap();
        let leaf = new.join("child/data");
        fs::write(&leaf, "abc").unwrap();
        let cancel = AtomicBool::new(false);
        let rec = receipt(&old, &new, true, &cancel).unwrap();
        assert_eq!(rec.entries.len(), 4);
        fs::write(&leaf, "xyz").unwrap();
        assert!(rec.apply(&cancel).is_err());
        assert_eq!(fs::read(&leaf).unwrap(), b"xyz");
        assert!(inspect(&new, &cancel, Some(&rec.entries), false).is_err());
        let rec = receipt(&old, &new, true, &cancel).unwrap();
        fs::write(new.join("extra"), "not ours").unwrap();
        assert!(rec.apply(&cancel).is_err());
        assert!(!old.exists());
        fs::remove_dir(new.join("child/empty")).unwrap();
        assert!(inspect(&new, &cancel, Some(&rec.entries), false).is_err());
        fs::create_dir(new.join("child/empty")).unwrap();
        fs::create_dir(&old).unwrap();
        let rec = receipt(&old, &new, true, &cancel).unwrap();
        assert!(rec.apply(&cancel).is_err());
        fs::remove_dir(&old).unwrap();
        assert!(rec.apply(&AtomicBool::new(true)).is_err());
        #[cfg(windows)]
        {
            rec.apply(&cancel).unwrap();
            assert!(old.join("child/empty").is_dir());
            assert_eq!(fs::read(old.join("extra")).unwrap(), b"not ours");
            assert!(!new.exists());
        }
    }
}
