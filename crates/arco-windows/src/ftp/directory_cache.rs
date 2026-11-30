use super::{Connection, Listing, ResolvedLink, Session, Url, check_cancel};
use arco_core::profile::NetworkDirectoryCache;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Mutex, atomic::AtomicBool};
use std::time::{Duration, Instant};

const LISTING_LIMIT: usize = 8 * 1024 * 1024;
const PATH_LIMIT: usize = 1024 * 1024;
const ENTRY_LIMIT: usize = 64;

type Key = (u64, Url);

struct Timed<T> {
    value: T,
    saved: Instant,
    bytes: usize,
}

struct Table<T>(BTreeMap<Key, Timed<T>>);

impl<T> Default for Table<T> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<T: Clone> Table<T> {
    fn get(&self, key: &Key, seconds: u32) -> Option<T> {
        self.0.get(key).and_then(|entry| {
            (entry.saved.elapsed() < Duration::from_secs(u64::from(seconds)))
                .then(|| entry.value.clone())
        })
    }

    fn save(&mut self, key: Key, value: &T, bytes: usize, capacity: usize) {
        if bytes > capacity {
            return;
        }
        self.0.insert(
            key,
            Timed {
                value: value.clone(),
                saved: Instant::now(),
                bytes,
            },
        );
        while self.0.len() > ENTRY_LIMIT
            || self.0.values().map(|entry| entry.bytes).sum::<usize>() > capacity
        {
            if let Some(oldest) = self.0.iter().min_by_key(|(_, entry)| entry.saved) {
                let key = oldest.0.clone();
                self.0.remove(&key);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Cache {
    revision: u64,
    writers: usize,
    listings: Table<Listing>,
    directories: Table<Url>,
    links: Table<Url>,
}

impl Cache {
    fn clear(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.listings.0.clear();
        self.directories.0.clear();
        self.links.0.clear();
    }

    fn probe<T: Clone>(
        &self,
        table: &Table<T>,
        key: &Key,
        seconds: u32,
    ) -> (Option<T>, Option<u64>) {
        if self.writers != 0 || seconds == 0 {
            return (None, None);
        }
        (table.get(key, seconds), Some(self.revision))
    }

    fn accepts(&self, revision: Option<u64>) -> bool {
        self.writers == 0 && revision == Some(self.revision)
    }
}

pub(super) struct Mutation<'a>(&'a Mutex<Cache>);

impl Drop for Mutation<'_> {
    fn drop(&mut self) {
        if let Ok(mut cache) = self.0.lock() {
            cache.writers -= 1;
            cache.clear();
        }
    }
}

impl Connection {
    pub fn with_directory_cache(mut self, policy: NetworkDirectoryCache) -> io::Result<Self> {
        policy.validate()?;
        self.directory_cache = policy;
        Ok(self)
    }
}

impl Session {
    fn cache_key(&self, url: &Url) -> Key {
        let scope = self
            .winscp_crypto
            .as_ref()
            .map_or(0, |view| view.cache_id());
        (scope, url.clone())
    }

    pub fn clear_directory_cache(&self) {
        if let Ok(mut cache) = self.navigation_cache.lock() {
            cache.clear();
        }
    }

    pub(super) fn navigation_mutation(&self) -> Option<Mutation<'_>> {
        if self.connection.directory_cache.disabled() {
            return None;
        }
        let mut cache = self.navigation_cache.lock().ok()?;
        cache.clear();
        cache.writers += 1;
        Some(Mutation(&self.navigation_cache))
    }

    pub fn list_for_navigation(
        &self,
        directory: &Url,
        refresh: bool,
        cancel: &AtomicBool,
    ) -> io::Result<Listing> {
        self.validate(directory)?;
        check_cancel(cancel)?;
        let policy = self.connection.directory_cache;
        if policy.disabled() {
            return self.list(directory, cancel);
        }
        if refresh {
            self.clear_directory_cache();
        }
        let key = self.cache_key(directory);
        let (cached, revision) = self
            .navigation_cache
            .lock()
            .map(|cache| cache.probe(&cache.listings, &key, policy.listing_seconds))
            .unwrap_or_default();
        if let Some(listing) = cached {
            return Ok(listing);
        }
        let listing = match &self.winscp_crypto {
            Some(view) if policy.path_seconds != 0 => {
                view.list_for_navigation(self, directory, cancel)?
            }
            _ => self.list(directory, cancel)?,
        };
        check_cancel(cancel)?;
        if let Ok(mut cache) = self.navigation_cache.lock()
            && cache.accepts(revision)
        {
            let bytes = directory.as_str().len()
                + listing
                    .entries
                    .iter()
                    .map(|entry| {
                        std::mem::size_of_val(entry)
                            + entry.name.len()
                            + entry.modified.as_ref().map_or(0, String::len)
                            + entry.unique.as_ref().map_or(0, String::len)
                    })
                    .sum::<usize>();
            cache.listings.save(key, &listing, bytes, LISTING_LIMIT);
        }
        Ok(listing)
    }

    pub(super) fn with_navigation_directory<T>(
        &self,
        logical: &Url,
        resolve: impl FnOnce() -> io::Result<Url>,
        read: impl Fn(&Url, bool) -> io::Result<T>,
    ) -> io::Result<T> {
        let key = self.cache_key(logical);
        let (cached, revision) = self
            .navigation_cache
            .lock()
            .map(|cache| {
                cache.probe(
                    &cache.directories,
                    &key,
                    self.connection.directory_cache.path_seconds,
                )
            })
            .unwrap_or_default();
        if let Some(wire) = cached {
            match read(&wire, true) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                result => return result,
            }
        }
        let wire = resolve()?;
        let value = read(&wire, false)?;
        if let Ok(mut cache) = self.navigation_cache.lock()
            && cache.accepts(revision)
        {
            cache.directories.save(
                key,
                &wire,
                logical.as_str().len() + wire.as_str().len(),
                PATH_LIMIT,
            );
        }
        Ok(value)
    }

    pub fn resolve_remote_link_for_navigation(
        &self,
        directory: &Url,
        name: &str,
        cancel: &AtomicBool,
    ) -> io::Result<ResolvedLink> {
        if self.connection.directory_cache.path_seconds == 0 {
            return self.resolve_remote_link(directory, name, cancel);
        }
        let link = self.file(directory, name)?;
        check_cancel(cancel)?;
        let key = self.cache_key(&link);
        let (cached, revision) = self
            .navigation_cache
            .lock()
            .map(|cache| {
                cache.probe(
                    &cache.links,
                    &key,
                    self.connection.directory_cache.path_seconds,
                )
            })
            .unwrap_or_default();
        if let Some(target) = cached {
            return Ok(ResolvedLink::Directory(target));
        }
        let result = self.resolve_remote_link(directory, name, cancel)?;
        check_cancel(cancel)?;
        if let ResolvedLink::Directory(target) = &result
            && let Ok(mut cache) = self.navigation_cache.lock()
            && cache.accepts(revision)
        {
            cache.links.save(
                key,
                target,
                link.as_str().len() + target.as_str().len(),
                PATH_LIMIT,
            );
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_cache_respects_view_expiration_and_mutation_epoch() {
        let url = Url::parse("sftp://localhost/folder/").unwrap();
        let key = (1, url.clone());
        let lock = Mutex::new(Cache::default());
        let mut cache = lock.lock().unwrap();
        cache.directories.save(key.clone(), &url, 1, PATH_LIMIT);
        assert_eq!(
            cache.probe(&cache.directories, &key, 1).0,
            Some(url.clone())
        );
        assert_eq!(cache.probe(&cache.directories, &(2, url), 1).0, None);
        let expired = cache.directories.0.get_mut(&key).unwrap();
        expired.saved -= Duration::from_secs(2);
        let (entry, revision) = cache.probe(&cache.directories, &key, 1);
        assert!(entry.is_none());
        cache.clear();
        cache.writers += 1;
        assert_eq!(cache.probe(&cache.directories, &key, 1), (None, None));
        drop(cache);
        drop(Mutation(&lock));
        let cache = lock.lock().unwrap();
        assert!(!cache.accepts(revision));
        assert!(cache.accepts(Some(cache.revision)));
    }

    #[test]
    #[ignore = "requires scripts/test-sftp-reference.py"]
    fn reference_sftp_navigation_cache() {
        use arco_core::winscp_crypto::Key;
        use std::{env, fs};

        let cancel = AtomicBool::new(false);
        let fixture = tempfile::tempdir_in(env::var_os("ARCO_SFTP_TEST_ROOT").unwrap()).unwrap();
        let name = fixture.path().file_name().unwrap().to_str().unwrap();
        let open = |listing_seconds, path_seconds| {
            Connection::new(
                &env::var("ARCO_SFTP_TEST_URL").unwrap(),
                "arco",
                super::super::Security::Sftp,
            )
            .unwrap()
            .with_ssh(&env::var("ARCO_SFTP_TEST_FINGERPRINT").unwrap(), None)
            .unwrap()
            .with_directory_cache(NetworkDirectoryCache {
                listing_seconds,
                path_seconds,
            })
            .unwrap()
            .authenticate("fixture-only")
            .unwrap()
        };
        let session = open(60, 60);
        let root = session
            .child_directory(&session.initial_directory(), name)
            .unwrap();
        let names = |session: &Session, path: &Url, refresh| {
            session
                .list_for_navigation(path, refresh, &cancel)
                .unwrap()
                .entries
                .into_iter()
                .map(|entry| entry.name)
                .collect::<Vec<_>>()
        };
        assert!(names(&session, &root, false).is_empty());
        fs::write(fixture.path().join("external.txt"), "external").unwrap();
        assert!(names(&session.clone(), &root, false).is_empty());
        assert_eq!(
            session.list_sync(&root, &cancel).unwrap().entries[0].name,
            "external.txt"
        );
        assert_eq!(names(&session, &root, true), ["external.txt"]);
        session
            .create_sync_directory(&root, "created", &cancel)
            .unwrap();
        assert!(names(&session, &root, false).contains(&"created".into()));

        let key = "a1".repeat(32);
        let codec = Key::from_hex(&key).unwrap();
        let physical = fixture
            .path()
            .join(codec.encrypt_name("Encrypted").unwrap());
        fs::create_dir(&physical).unwrap();
        fs::write(physical.join("first.txt"), "first").unwrap();
        session.clear_directory_cache();
        assert!(!names(&session, &root, false).contains(&"Encrypted".into()));
        assert!(
            names(
                &session.with_winscp_encryption(&root, &key).unwrap(),
                &root,
                false
            )
            .contains(&"Encrypted".into())
        );

        let view = open(0, 60).with_winscp_encryption(&root, &key).unwrap();
        let logical = view.child_directory(&root, "Encrypted").unwrap();
        assert_eq!(names(&view, &logical, false), ["first.txt"]);
        fs::write(physical.join("second.txt"), "second").unwrap();
        assert_eq!(names(&view, &logical, false), ["first.txt", "second.txt"]);
        let renamed = fixture
            .path()
            .join(codec.encrypt_name("Encrypted").unwrap());
        fs::rename(&physical, &renamed).unwrap();
        assert_eq!(names(&view, &logical, false), ["first.txt", "second.txt"]);
        let other = session.child_directory(&root, "created").unwrap();
        fs::write(
            fixture.path().join("created").join("secret.txt"),
            "outside the encrypted directory",
        )
        .unwrap();
        fs::remove_dir_all(&renamed).unwrap();
        let raw_name = renamed.file_name().unwrap().to_str().unwrap();
        session
            .create_remote_link(
                &root,
                raw_name,
                "created",
                super::super::RemoteLinkKind::Symbolic,
                &cancel,
            )
            .unwrap();
        assert!(view.list_for_navigation(&logical, false, &cancel).is_err());
        assert_eq!(names(&session, &other, true), ["secret.txt"]);
        let link = session
            .list(&root, &cancel)
            .unwrap()
            .entries
            .into_iter()
            .find(|row| row.name == raw_name)
            .unwrap();
        session.delete_sync_entry(&root, &link, &cancel).unwrap();
    }
}
