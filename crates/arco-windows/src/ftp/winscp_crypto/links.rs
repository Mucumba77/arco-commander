use super::{Row, View};
use crate::ftp::{
    RemoteLinkKind, ResolvedLink, Session, Url, check_cancel, check_segment, invalid_input,
};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::AtomicBool;

impl View {
    pub(in crate::ftp) fn link_target(
        &self,
        session: &Session,
        parent: &Url,
        name: &str,
        cancel: &AtomicBool,
    ) -> io::Result<String> {
        let raw = self.raw_session(session);
        let wire = self.directory(&raw, parent, cancel)?;
        let row = self.row(&raw, &wire, name, cancel)?;
        if !row.wire.symlink {
            return Err(invalid_input(
                "Der Eintrag ist kein symbolischer Serverlink.",
            ));
        }
        let stored = raw.remote_link_target(&wire, &row.wire.name, cancel)?;
        self.display_target(&wire, &stored)
    }

    pub(in crate::ftp) fn create_link(
        &self,
        session: &Session,
        parent: &Url,
        name: &str,
        target: &str,
        kind: RemoteLinkKind,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        if kind != RemoteLinkKind::Symbolic {
            return Err(super::unsupported());
        }
        let _guard = self.lock(cancel)?;
        let raw = self.raw_session(session);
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
        let encoded = self.encode_target(session, &raw, parent, &wire, target, cancel)?;
        raw.create_remote_link(&wire, &self.key.encrypt_name(name)?, &encoded, kind, cancel)
    }

    pub(in crate::ftp) fn update_link(
        &self,
        session: &Session,
        parent: &Url,
        name: &str,
        before: &str,
        target: &str,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let _guard = self.lock(cancel)?;
        let raw = self.raw_session(session);
        let wire = self.directory(&raw, parent, cancel)?;
        let row = self.row(&raw, &wire, name, cancel)?;
        if !row.wire.symlink {
            return Err(invalid_input(
                "Der Eintrag ist kein symbolischer Serverlink.",
            ));
        }
        let previous = raw.remote_link_target(&wire, &row.wire.name, cancel)?;
        if self.display_target(&wire, &previous)? != before {
            return Err(io::Error::other(
                "Das Linkziel wurde inzwischen geändert. Öffne den Dialog erneut.",
            ));
        }
        let encoded = self.encode_target(session, &raw, parent, &wire, target, cancel)?;
        raw.update_remote_link(&wire, &row.wire.name, &previous, &encoded, cancel)
    }

    pub(in crate::ftp) fn resolve_link(
        &self,
        session: &Session,
        parent: &Url,
        name: &str,
        cancel: &AtomicBool,
    ) -> io::Result<ResolvedLink> {
        let raw = self.raw_session(session);
        let wire = self.directory(&raw, parent, cancel)?;
        let link = self.row(&raw, &wire, name, cancel)?;
        if !link.wire.symlink {
            return Err(invalid_input(
                "Der Eintrag ist kein symbolischer Serverlink.",
            ));
        }
        let root = Session::directory_path(self.root());
        let link_path = Session::directory_path(&raw.file(&wire, &link.wire.name)?);
        let mut pending = components(beneath(&root, &link_path)?)
            .map(str::to_owned)
            .collect::<VecDeque<_>>();
        let mut folders = vec![(self.root().clone(), self.root().clone())];
        let mut links = 0;
        // Walk physical components in the order the server would resolve them.
        // Never send a request through a link or outside the mounted root.
        while let Some(part) = pending.pop_front() {
            check_cancel(cancel)?;
            match part.as_str() {
                "." => continue,
                ".." if folders.len() == 1 => return Err(outside()),
                ".." => {
                    folders.pop();
                    continue;
                }
                _ => check_segment(&part)?,
            }
            let (wire, logical) = folders.last().expect("mounted root");
            let clear = self.key.decrypt_name(&part)?;
            let entry = self.row(&raw, wire, clear.as_deref().unwrap_or(&part), cancel)?;
            if entry.wire.name != part {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Der symbolische Serverlink verweist auf einen anderen Servereintrag.",
                ));
            }
            if entry.wire.symlink {
                links += 1;
                if links > 40 {
                    return Err(io::Error::other(
                        "Die symbolischen Serverlinks bilden eine Schleife oder Kette mit mehr als 40 Einträgen.",
                    ));
                }
                let stored = raw.remote_link_target(wire, &entry.wire.name, cancel)?;
                check_target(&stored)?;
                let target = if stored.starts_with('/') {
                    folders.truncate(1);
                    beneath(&root, &stored)?
                } else {
                    stored.as_str()
                };
                if target.ends_with('/') {
                    pending.push_front(".".to_owned());
                }
                for part in target.rsplit('/').filter(|part| !part.is_empty()) {
                    pending.push_front(part.to_owned());
                }
                continue;
            }
            match entry.display.directory {
                Some(true) => folders.push((
                    raw.child_directory(wire, &entry.wire.name)?,
                    session.child_directory(logical, &entry.display.name)?,
                )),
                Some(false) if pending.is_empty() => {
                    return Ok(ResolvedLink::File(logical.clone(), entry.display));
                }
                _ => {
                    return Err(invalid_input(
                        "Das Linkziel ist keine reguläre Datei und kein Ordner.",
                    ));
                }
            }
        }
        Ok(ResolvedLink::Directory(
            folders.pop().expect("mounted root").1,
        ))
    }

    fn encode_target(
        &self,
        session: &Session,
        raw: &Session,
        logical_parent: &Url,
        wire_parent: &Url,
        target: &str,
        cancel: &AtomicBool,
    ) -> io::Result<String> {
        let root = Session::directory_path(self.root());
        let base = Session::directory_path(logical_parent);
        let logical = normalized_target(&root, &base, target)?;
        let (parent, row) = self.locate(session, raw, &root, &logical, cancel)?;
        let destination = if let Some(row) = row {
            if row.wire.directory.is_none() && !row.wire.symlink {
                return Err(invalid_input(
                    "Das Linkziel ist keine reguläre Datei und kein Ordner.",
                ));
            }
            Session::directory_path(&raw.file(&parent, &row.wire.name)?)
        } else {
            format!("/{}", root.trim_matches('/'))
        };
        Ok(relative_if_needed(
            &Session::directory_path(wire_parent),
            &destination,
            target,
        ))
    }

    fn display_target(&self, wire_parent: &Url, stored: &str) -> io::Result<String> {
        let root = Session::directory_path(self.root());
        normalized_target(&root, &Session::directory_path(wire_parent), stored)?;
        let absolute = stored.starts_with('/');
        let tail = if absolute {
            beneath(&root, stored)?
        } else {
            stored
        };
        // Keep dot components. Removing "folder/.." here changes the meaning
        // of a stored link when "folder" is itself a symbolic link.
        let mut parts = Vec::new();
        for part in tail.split('/') {
            parts.push(
                self.key
                    .decrypt_name(part)?
                    .unwrap_or_else(|| part.to_owned()),
            );
        }
        let path = parts.join("/");
        if absolute {
            Ok(format!("{}/{path}", root.trim_end_matches('/')))
        } else {
            Ok(path)
        }
    }

    fn locate(
        &self,
        session: &Session,
        raw: &Session,
        root: &str,
        logical: &str,
        cancel: &AtomicBool,
    ) -> io::Result<(Url, Option<Row>)> {
        if beneath(root, logical)?.is_empty() {
            return Ok((self.root().clone(), None));
        }
        let (folder, leaf) = logical.rsplit_once('/').expect("absolute server path");
        let parent = self.directory(raw, &session.directory(folder)?, cancel)?;
        let row = self.row(raw, &parent, leaf, cancel)?;
        Ok((parent, Some(row)))
    }
}

fn normalized_target(root: &str, parent: &str, target: &str) -> io::Result<String> {
    check_target(target)?;
    let mut path = components(root).collect::<Vec<_>>();
    let root_len = path.len();
    let remaining = if target.starts_with('/') {
        beneath(root, target)?
    } else {
        path.extend(components(beneath(root, parent)?));
        target
    };
    for part in components(remaining) {
        match part {
            "." => (),
            ".." if path.len() > root_len => {
                path.pop();
            }
            ".." => return Err(outside()),
            part => {
                check_segment(part)?;
                path.push(part);
            }
        }
    }
    Ok(format!("/{}", path.join("/")))
}

fn check_target(target: &str) -> io::Result<()> {
    if target.is_empty() || target.len() > 4096 || target.chars().any(char::is_control) {
        Err(invalid_input("Gib ein gültiges Serverlink-Ziel ein."))
    } else {
        Ok(())
    }
}

fn relative_if_needed(parent: &str, target: &str, requested: &str) -> String {
    if requested.starts_with('/') {
        return target.to_owned();
    }
    let parent = components(parent).collect::<Vec<_>>();
    let target = components(target).collect::<Vec<_>>();
    let common = parent
        .iter()
        .zip(&target)
        .take_while(|(left, right)| left == right)
        .count();
    let path = std::iter::repeat_n("..", parent.len() - common)
        .chain(target[common..].iter().copied())
        .collect::<Vec<_>>()
        .join("/");
    if path.is_empty() {
        ".".to_owned()
    } else {
        path
    }
}

fn components(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|part| !part.is_empty())
}

fn beneath<'a>(root: &str, path: &'a str) -> io::Result<&'a str> {
    let root = root.trim_end_matches('/');
    if path.trim_end_matches('/') == root {
        Ok("")
    } else {
        path.strip_prefix(root)
            .and_then(|suffix| suffix.strip_prefix('/'))
            .ok_or_else(outside)
    }
}

fn outside() -> io::Error {
    invalid_input("Das Serverlink-Ziel liegt außerhalb des verschlüsselten Serverordners.")
}
