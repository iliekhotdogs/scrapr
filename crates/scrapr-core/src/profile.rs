//! Browser profiles: where saved logins live.
//!
//! A profile is a Chrome user-data directory owned by scrapr, under
//! `<home>/profiles/<name>`. Next to it sit two small files:
//!
//! * `<name>.lock`  - held while a browser is using the profile, so two
//!   scrapr processes never open the same profile at once;
//! * `<name>.sites` - the sites the user logged in to with `scrapr login`.
//!
//! The saved profile is only used for the sites listed in `<name>.sites`.
//! Every other page is rendered in a throwaway profile, so a page that
//! scrapr was merely asked to read never runs in a browser that holds the
//! user's sessions.

use crate::rate::registrable_domain;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// An exclusive, cross-process lock on a profile. Released on drop (and by
/// the operating system if the process dies).
#[derive(Debug)]
pub struct ProfileLock {
    _file: File,
    path: PathBuf,
}

impl ProfileLock {
    /// Take the lock at `path`, waiting up to `timeout`. `Ok(None)` means
    /// somebody else still held it when the time ran out.
    pub async fn acquire(path: &Path, timeout: Duration) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        let deadline = Instant::now() + timeout;
        let mut announced = false;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Some(Self {
                        _file: file,
                        path: path.to_path_buf(),
                    }));
                }
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    if !announced {
                        tracing::info!("waiting for the browser profile to become free");
                        announced = true;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Is a Chrome process currently running on this user-data directory?
///
/// Chrome marks a directory it is using with a singleton file: `lockfile`
/// on Windows (held open exclusively and deleted on exit), `SingletonLock`
/// elsewhere.
pub fn chrome_is_using(user_data_dir: &Path) -> bool {
    if cfg!(windows) {
        let marker = user_data_dir.join("lockfile");
        if !marker.exists() {
            return false;
        }
        // Chrome lets others read the file it holds but not write to it, so
        // being able to open it for writing means it is a leftover from a
        // crashed browser.
        OpenOptions::new().write(true).open(&marker).is_err()
    } else {
        std::fs::symlink_metadata(user_data_dir.join("SingletonLock")).is_ok()
    }
}

/// Wait until no Chrome is using `user_data_dir`. Returns false on timeout.
pub async fn wait_until_free(user_data_dir: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while chrome_is_using(user_data_dir) {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    true
}

/// The site key for a host: its registrable domain, or the host itself for
/// IP addresses and single-label names.
pub fn site_key(host: &str) -> String {
    registrable_domain(host.trim().trim_end_matches('.'))
}

/// Read the sites a profile is logged in to. A missing file is an empty set.
pub fn load_sites(path: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_ascii_lowercase)
                .collect()
        })
        .unwrap_or_default()
}

/// Record that the profile holds a login for these hosts.
pub fn add_sites<I, S>(path: &Path, hosts: I) -> io::Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut sites = load_sites(path);
    let before = sites.len();
    for h in hosts {
        let key = site_key(h.as_ref());
        if !key.is_empty() {
            sites.insert(key);
        }
    }
    if sites.len() == before && path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut body = String::from("# Sites this scrapr profile is logged in to (one per line).\n");
    for s in &sites {
        body.push_str(s);
        body.push('\n');
    }
    std::fs::write(path, body)
}

/// Does the set of logged-in sites cover `host`?
pub fn covers(sites: &BTreeSet<String>, host: &str) -> bool {
    !sites.is_empty() && sites.contains(&site_key(host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles").join("p.lock");
        let first = ProfileLock::acquire(&path, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(first.is_some());
        // A second taker times out while the first is alive...
        let second = ProfileLock::acquire(&path, Duration::from_millis(300))
            .await
            .unwrap();
        assert!(second.is_none());
        // ...and succeeds once it is dropped.
        drop(first);
        let third = ProfileLock::acquire(&path, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(third.is_some());
    }

    #[tokio::test]
    async fn a_waiting_taker_gets_the_lock_when_it_frees_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.lock");
        let first = ProfileLock::acquire(&path, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        let waiter = {
            let path = path.clone();
            tokio::spawn(async move { ProfileLock::acquire(&path, Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(400)).await;
        drop(first);
        assert!(waiter.await.unwrap().unwrap().is_some());
    }

    #[test]
    fn sites_are_stored_by_registrable_domain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles").join("default.sites");
        assert!(load_sites(&path).is_empty());
        add_sites(&path, ["www.reddit.com", "old.reddit.com", "X.com"]).unwrap();
        add_sites(&path, ["127.0.0.1"]).unwrap();
        let sites = load_sites(&path);
        assert_eq!(
            sites.iter().map(String::as_str).collect::<Vec<_>>(),
            ["127.0.0.1", "reddit.com", "x.com"]
        );
        assert!(covers(&sites, "new.reddit.com"));
        assert!(covers(&sites, "reddit.com"));
        assert!(covers(&sites, "127.0.0.1"));
        assert!(!covers(&sites, "example.com"));
        assert!(!covers(&sites, "notreddit.com"));
        assert!(!covers(&BTreeSet::new(), "reddit.com"));
    }

    #[test]
    fn an_unused_directory_is_not_in_use() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!chrome_is_using(dir.path()));
        if cfg!(windows) {
            // a stale marker that nobody holds open does not count
            std::fs::write(dir.path().join("lockfile"), b"").unwrap();
            assert!(!chrome_is_using(dir.path()));
        }
    }
}
