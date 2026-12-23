//! Warm Maven daemons kept between finite jobs. Each one lives in the Job Object
//! of the jobs that use it, so cancelling a job or closing the owner still ends
//! Maven, its forks and the daemon together.
use crate::engine::ProcessTree;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) const IDLE_LIMIT: Duration = Duration::from_secs(10 * 60);
const MAX_IDLE: usize = 2;

pub(crate) struct Daemon {
    pub tree: Arc<ProcessTree>,
    key: String,
    storage: PathBuf,
    idle_since: Instant,
}
impl Daemon {
    pub fn new(root: &Path, key: String, id: &str) -> crate::model::Result<Self> {
        let storage = root.join(id);
        fs::create_dir_all(&storage).map_err(|e| e.to_string())?;
        Ok(Self { tree: Arc::new(ProcessTree::new(true)?), key, storage, idle_since: Instant::now() })
    }
    /// A private registry: the client can only find the daemon of this tree.
    pub fn argument(&self) -> String {
        format!("-Dmvnd.daemonStorage={}", self.storage.display())
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        self.tree.terminate();
        // Windows releases the daemon's log shortly after termination. Whatever
        // remains is removed when the next owner starts.
        for _ in 0..20 {
            if fs::remove_dir_all(&self.storage).is_ok() || !self.storage.exists() { break; }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The whole environment identifies a daemon: configurations that differ in a
/// database, JDK or JVM options never share one.
pub(crate) fn key(executable: &str, environment: &BTreeMap<String, String>) -> String {
    let mut digest = Sha256::new();
    for text in std::iter::once(executable).chain(environment.iter().flat_map(|(k, v)| [k.as_str(), v.as_str()])) {
        digest.update((text.len() as u64).to_le_bytes());
        digest.update(text);
    }
    format!("{:x}", digest.finalize())
}

pub(crate) struct Pool {
    root: PathBuf,
    idle: Mutex<Vec<Daemon>>,
}
impl Pool {
    pub fn new(home: &Path) -> Self {
        let root = home.join("mvnd");
        // The owner holds the data-directory mutex, so these belong to a dead owner.
        let _ = fs::remove_dir_all(&root);
        Self { root, idle: Mutex::new(Vec::new()) }
    }
    pub fn take(&self, key: String, id: &str) -> crate::model::Result<Daemon> {
        {
            let mut idle = self.idle.lock().unwrap();
            if let Some(at) = idle.iter().rposition(|daemon| daemon.key == key) {
                return Ok(idle.remove(at));
            }
        }
        Daemon::new(&self.root, key, id)
    }
    /// Keeps the daemon only when nothing else survived in its process tree.
    pub fn put(self: &Arc<Self>, mut daemon: Daemon) {
        if !daemon.tree.holds_only_daemon() { return; }
        daemon.idle_since = Instant::now();
        let evicted = {
            let mut idle = self.idle.lock().unwrap();
            idle.push(daemon);
            (idle.len() > MAX_IDLE).then(|| idle.remove(0))
        };
        drop(evicted);
        let pool = Arc::downgrade(self);
        std::thread::spawn(move || {
            std::thread::sleep(IDLE_LIMIT);
            if let Some(pool) = pool.upgrade() { drop(pool.remove(|daemon| daemon.idle_since.elapsed() >= IDLE_LIMIT)); }
        });
    }
    fn remove(&self, matches: impl Fn(&Daemon) -> bool) -> Vec<Daemon> {
        let mut idle = self.idle.lock().unwrap();
        let (removed, kept) = std::mem::take(&mut *idle).into_iter().partition(|daemon| matches(daemon));
        *idle = kept;
        removed
    }
    pub fn is_empty(&self) -> bool { self.idle.lock().unwrap().is_empty() }
    /// Frees memory without making the caller wait for the processes to end.
    pub fn release_all(&self) {
        let removed = self.remove(|_| true);
        if !removed.is_empty() { std::thread::spawn(move || drop(removed)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_separates_any_environment_difference() {
        let one = BTreeMap::from([("DB_URL".into(), "a".into())]);
        let two = BTreeMap::from([("DB_URL".into(), "b".into())]);
        let shifted = BTreeMap::from([("DB_UR".into(), "La".into())]);
        assert_eq!(key("mvnd.exe", &one), key("mvnd.exe", &one.clone()));
        assert_ne!(key("mvnd.exe", &one), key("mvnd.exe", &two));
        assert_ne!(key("mvnd.exe", &one), key("mvnd.exe", &shifted));
        assert_ne!(key("mvnd.exe", &one), key("other.exe", &one));
    }
}
