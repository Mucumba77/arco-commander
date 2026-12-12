use super::{PROFILE_VERSION, Profile};
use serde_json::Value;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};
use tempfile::NamedTempFile;

#[derive(Default, Debug)]
pub(super) struct Baseline(Mutex<Option<Value>>);

impl Clone for Baseline {
    fn clone(&self) -> Self {
        Self(Mutex::new(
            self.0.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        ))
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut stage = NamedTempFile::new_in(path.parent().unwrap())?;
    stage.write_all(bytes)?;
    stage.as_file().sync_all()?;
    stage.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn merge(base: &Value, ours: &Value, disk: &Value) -> io::Result<Value> {
    let mut merged = disk.clone();
    let map = merged.as_object_mut().unwrap();
    for key in base
        .as_object()
        .unwrap()
        .keys()
        .chain(ours.as_object().unwrap().keys())
    {
        if ours.get(key) == base.get(key) {
            continue;
        }
        if disk.get(key) != base.get(key)
            && disk.get(key) != ours.get(key)
            && !matches!(
                key.as_str(),
                "window_placement" | "panels" | "active_panel" | "split_ratio"
            )
        {
            return Err(io::Error::other(format!(
                "Das Profil wurde parallel geändert ({key}). Bitte vor dem Speichern neu laden."
            )));
        }
        match ours.get(key) {
            Some(value) => {
                map.insert(key.clone(), value.clone());
            }
            None => {
                map.remove(key);
            }
        }
    }
    Ok(merged)
}
impl Profile {
    pub fn adopt_baseline(&mut self, other: &Self) {
        self.baseline = other.baseline.clone();
    }
    pub fn load(path: &Path) -> io::Result<Self> {
        let mut profile: Self = match fs::read(path) {
            Ok(content) => serde_json::from_slice(&content).map_err(io::Error::other)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e),
        };
        if profile.version != PROFILE_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported profile version",
            ));
        }
        profile.baseline = Baseline(Mutex::new(Some(serde_json::to_value(&profile)?)));
        Ok(profile)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let path = std::path::absolute(path)?;
        fs::create_dir_all(path.parent().unwrap())?;
        let guard = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(sibling(&path, ".lock"))?;
        guard.try_lock().map_err(|_| {
            io::Error::other("Profil wird gerade gespeichert. Bitte erneut versuchen.")
        })?;
        let mut base = self
            .baseline
            .0
            .lock()
            .map_err(|_| io::Error::other("Profil gesperrt."))?;
        let ours = serde_json::to_value(self)?;
        let disk = Self::load(&path)?;
        let current = serde_json::to_value(&disk)?;
        let merged = match base.as_ref() {
            Some(old) => merge(old, &ours, &current)?,
            None => ours.clone(),
        };
        if !path.try_exists()? || current != merged {
            let mut data = serde_json::to_vec_pretty(&merged)?;
            data.push(b'\n');
            if path.try_exists()? {
                atomic(&sibling(&path, ".bak"), &fs::read(&path)?)?;
            }
            atomic(&path, &data)?;
        }
        // Keep the in-memory baseline: unchanged fields must not revert concurrent edits on the next save.
        *base = Some(ours);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_profiles_merge_independent_fields_and_reject_overlaps() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("profile.json");
        let mut a = Profile::load(&p).unwrap();
        let mut b = Profile::load(&p).unwrap();
        a.favorites.push("A".into());
        a.save(&p).unwrap();
        b.show_hidden = !b.show_hidden;
        b.save(&p).unwrap();
        b.save(&p).unwrap();
        let saved = Profile::load(&p).unwrap();
        assert_eq!(saved.favorites, a.favorites);
        assert_eq!(saved.show_hidden, b.show_hidden);
        assert_eq!(
            Profile::load(&sibling(&p, ".bak")).unwrap().favorites,
            a.favorites
        );
        b.favorites.push("B".into());
        assert!(b.save(&p).is_err());
        assert_eq!(Profile::load(&p).unwrap().favorites, a.favorites);
    }
}
