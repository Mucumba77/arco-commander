use super::{Row, View};
use crate::ftp::{Entry, Session, Url, check_segment, invalid_input};
use std::io;
use std::sync::atomic::AtomicBool;

impl View {
    pub(super) fn check_trash_root(&self, raw: &Session, cancel: &AtomicBool) -> io::Result<()> {
        let trash = raw.recycle_directory()?;
        let name = Session::directory_name(&trash).expect("configured trash name");
        if self
            .rows(raw, self.root(), true, cancel)?
            .get(&name)
            .is_some_and(|row| row.wire.name != name || row.wire.directory != Some(true))
        {
            return Err(invalid_input("Der Name des Server-Papierkorbs ist belegt."));
        }
        Ok(())
    }

    pub(in crate::ftp) fn ensure_trash(
        &self,
        session: &Session,
        cancel: &AtomicBool,
    ) -> io::Result<Url> {
        let _guard = self.lock(cancel)?;
        let raw = self.raw_session(session);
        self.check_trash_root(&raw, cancel)?;
        raw.ensure_recycle_directory(cancel)
    }

    pub(in crate::ftp) fn recycle(
        &self,
        session: &Session,
        parent: &Url,
        before: &Entry,
        cancel: &AtomicBool,
    ) -> io::Result<String> {
        let _guard = self.lock(cancel)?;
        self.with_entry(session, parent, before, cancel, |raw, wire, entry| {
            self.check_trash_root(raw, cancel)?;
            raw.recycle_entry(wire, entry, cancel)
        })
    }

    pub(in crate::ftp) fn restore(
        &self,
        session: &Session,
        slot: &str,
        destination: &Url,
        cancel: &AtomicBool,
    ) -> io::Result<Entry> {
        check_segment(slot)?;
        let _guard = self.lock(cancel)?;
        let raw = self.raw_session(session);
        self.check_trash_root(&raw, cancel)?;
        let trash = raw.recycle_directory()?;
        let slot_dir = raw.child_directory(&trash, slot)?;
        let saved = raw.list_sync(&slot_dir, cancel)?;
        let [entry] = saved.entries.as_slice() else {
            return Err(invalid_input(
                "Der Papierkorbeintrag enthält keinen eindeutigen Servereintrag.",
            ));
        };
        let entry = Row::new(entry.clone(), &self.key)?;
        let wire = self.directory(&raw, destination, cancel)?;
        if self
            .rows(&raw, &wire, true, cancel)?
            .contains_key(&entry.display.name.to_lowercase())
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Der Zielname ist bereits vorhanden.",
            ));
        }
        let restored = raw.restore_recycled_entry_inner(slot, &wire, Some(&entry.wire), cancel)?;
        Ok(Row::new(restored, &self.key)?.display)
    }
}
