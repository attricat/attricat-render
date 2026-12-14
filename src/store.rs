//! Jobs and their results on disk.
//!
//! Each job has a directory `jobs/k-<key>` (the prefix keeps keys such as
//! `..` plain names) holding
//! - `request.json`: the body, until the job finishes;
//! - `output`: the result, once it is done;
//! - `meta.json`: its status, written last and replaced atomically.
//!
//! An index of every job's [`Meta`] is kept in memory and rebuilt from the
//! `meta.json` files when the service starts.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::render::RenderError;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Done,
    Failed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "failed",
        }
    }

    pub fn finished(self) -> bool {
        matches!(self, Status::Done | Status::Failed)
    }
}

/// What is known of a job.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Meta {
    pub key: String,
    /// The SHA-256 of the request body, in hex.
    pub request_sha256: String,
    pub status: Status,
    /// Unix seconds.
    pub created: u64,
    /// Unix seconds, once done or failed.
    pub finished: Option<u64>,
    pub pages: Option<usize>,
    pub bytes: Option<u64>,
    /// The SHA-256 of the output, in hex.
    pub sha256: Option<String>,
    pub media_type: Option<String>,
    pub error: Option<RenderError>,
}

impl Meta {
    /// Whether the job's retention has run out at `now`.
    pub fn expired(&self, now: u64, retention: u64) -> bool {
        self.finished
            .is_some_and(|finished| now >= finished.saturating_add(retention))
    }
}

/// What a PUT of a key does.
#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    /// A key not seen (or expired): store and queue the job.
    New,
    /// The same key and body again: answer with the job's status.
    Same(Status),
    /// The same key with another body.
    Conflict,
}

/// What a PUT of `key` with a body hashing to `sha256` does, given the job
/// already stored under that key.
pub fn admit(existing: Option<&Meta>, sha256: &str, now: u64, retention: u64) -> Admission {
    match existing {
        None => Admission::New,
        Some(meta) if meta.expired(now, retention) => Admission::New,
        Some(meta) if meta.request_sha256 == sha256 => Admission::Same(meta.status),
        Some(_) => Admission::Conflict,
    }
}

/// Whether a key is one a client may use: `^[A-Za-z0-9._-]{1,128}$`.
pub fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Writes a file whole or not at all: to a temporary name, then renamed.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut file = fs::File::create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path)
}

pub struct Store {
    jobs_dir: PathBuf,
    retention: u64,
    index: Mutex<HashMap<String, Meta>>,
}

impl Store {
    /// Opens the store under `root`, creating it when missing. Returns it
    /// and the keys of jobs that were queued or running, oldest first, to
    /// queue again.
    pub fn open(root: &Path, retention: u64) -> std::io::Result<(Store, Vec<String>)> {
        let jobs_dir = root.join("jobs");
        fs::create_dir_all(&jobs_dir)?;
        let mut index = HashMap::new();
        let mut pending = Vec::new();
        for entry in fs::read_dir(&jobs_dir)? {
            let entry = entry?;
            let dir = entry.path();
            let meta = fs::read(dir.join("meta.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Meta>(&bytes).ok());
            let Some(mut meta) = meta else {
                // A job that never got as far as its status: drop it.
                let _ = fs::remove_dir_all(&dir);
                continue;
            };
            if !meta.status.finished() {
                if !dir.join("request.json").is_file() {
                    let _ = fs::remove_dir_all(&dir);
                    continue;
                }
                meta.status = Status::Queued;
                pending.push((meta.created, meta.key.clone()));
            }
            index.insert(meta.key.clone(), meta);
        }
        pending.sort();
        let store = Store {
            jobs_dir,
            retention,
            index: Mutex::new(index),
        };
        let pending: Vec<String> = pending.into_iter().map(|(_, key)| key).collect();
        for key in &pending {
            let meta = store.get(key).expect("indexed");
            store.save(&meta)?;
        }
        Ok((store, pending))
    }

    fn dir(&self, key: &str) -> PathBuf {
        self.jobs_dir.join(format!("k-{key}"))
    }

    pub fn output_path(&self, key: &str) -> PathBuf {
        self.dir(key).join("output")
    }

    fn save(&self, meta: &Meta) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(meta).map_err(std::io::Error::other)?;
        write_atomic(&self.dir(&meta.key).join("meta.json"), &bytes)
    }

    /// A job's status, unless it is unknown or expired.
    pub fn get(&self, key: &str) -> Option<Meta> {
        let index = self.index.lock().expect("store index");
        index
            .get(key)
            .filter(|meta| !meta.expired(now(), self.retention))
            .cloned()
    }

    /// Stores a job body under a key, unless the key is taken. Returns
    /// what the PUT does; on [`Admission::New`] the job is on disk, queued.
    pub fn put(&self, key: &str, body: &[u8]) -> std::io::Result<Admission> {
        let sha256 = sha256_hex(body);
        let created = now();
        let mut index = self.index.lock().expect("store index");
        let admission = admit(index.get(key), &sha256, created, self.retention);
        if admission != Admission::New {
            return Ok(admission);
        }
        let meta = Meta {
            key: key.to_owned(),
            request_sha256: sha256,
            status: Status::Queued,
            created,
            finished: None,
            pages: None,
            bytes: None,
            sha256: None,
            media_type: None,
            error: None,
        };
        // Holding the lock keeps a second PUT of the key from racing this
        // one; writing the request before the status means a status on
        // disk always has its request.
        let dir = self.dir(key);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        write_atomic(&dir.join("request.json"), body)?;
        self.save(&meta)?;
        index.insert(key.to_owned(), meta);
        Ok(Admission::New)
    }

    /// The body of a queued job.
    pub fn request(&self, key: &str) -> std::io::Result<Vec<u8>> {
        fs::read(self.dir(key).join("request.json"))
    }

    fn update(&self, key: &str, change: impl FnOnce(&mut Meta)) -> std::io::Result<()> {
        let mut index = self.index.lock().expect("store index");
        let Some(meta) = index.get_mut(key) else {
            return Ok(());
        };
        let mut next = meta.clone();
        change(&mut next);
        self.save(&next)?;
        *meta = next;
        Ok(())
    }

    pub fn set_running(&self, key: &str) -> std::io::Result<()> {
        self.update(key, |meta| meta.status = Status::Running)
    }

    /// Records a finished job: its output on success, or the error.
    pub fn finish(
        &self,
        key: &str,
        result: Result<(&[u8], usize, &str), RenderError>,
    ) -> std::io::Result<()> {
        let finished = now();
        match result {
            Ok((bytes, pages, media_type)) => {
                write_atomic(&self.output_path(key), bytes)?;
                let sha256 = sha256_hex(bytes);
                self.update(key, |meta| {
                    meta.status = Status::Done;
                    meta.finished = Some(finished);
                    meta.pages = Some(pages);
                    meta.bytes = Some(bytes.len() as u64);
                    meta.sha256 = Some(sha256);
                    meta.media_type = Some(media_type.to_owned());
                    meta.error = None;
                })?;
            }
            Err(error) => self.update(key, |meta| {
                meta.status = Status::Failed;
                meta.finished = Some(finished);
                meta.error = Some(error);
            })?,
        }
        let _ = fs::remove_file(self.dir(key).join("request.json"));
        Ok(())
    }

    /// Deletes the jobs whose retention ran out. Returns how many.
    pub fn sweep(&self) -> usize {
        let now = now();
        let mut index = self.index.lock().expect("store index");
        let expired: Vec<String> = index
            .values()
            .filter(|meta| meta.expired(now, self.retention))
            .map(|meta| meta.key.clone())
            .collect();
        for key in &expired {
            if fs::remove_dir_all(self.dir(key)).is_ok() || !self.dir(key).exists() {
                index.remove(key);
            }
        }
        expired.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(sha256: &str, status: Status, finished: Option<u64>) -> Meta {
        Meta {
            key: "k".into(),
            request_sha256: sha256.into(),
            status,
            created: 0,
            finished,
            pages: None,
            bytes: None,
            sha256: None,
            media_type: None,
            error: None,
        }
    }

    #[test]
    fn keys_are_checked() {
        for good in ["a", "Doc-1_v2.pdf", "..", &"x".repeat(128)] {
            assert!(valid_key(good), "{good}");
        }
        for bad in ["", "a/b", "a b", "ą", &"x".repeat(129), "a%2F"] {
            assert!(!valid_key(bad), "{bad}");
        }
    }

    #[test]
    fn a_key_is_reused_only_with_the_same_body() {
        assert_eq!(admit(None, "aa", 10, 100), Admission::New);
        let queued = meta("aa", Status::Queued, None);
        assert_eq!(
            admit(Some(&queued), "aa", 10, 100),
            Admission::Same(Status::Queued)
        );
        assert_eq!(admit(Some(&queued), "bb", 10, 100), Admission::Conflict);
        let done = meta("aa", Status::Done, Some(5));
        assert_eq!(
            admit(Some(&done), "aa", 10, 100),
            Admission::Same(Status::Done)
        );
        assert_eq!(admit(Some(&done), "bb", 10, 100), Admission::Conflict);
        // Once expired, the key is free again.
        assert_eq!(admit(Some(&done), "bb", 105, 100), Admission::New);
        assert_eq!(admit(Some(&done), "aa", 105, 100), Admission::New);
    }

    #[test]
    fn a_store_survives_reopening() {
        let root = std::env::temp_dir().join(format!(
            "attricat-render-store-{}-{}",
            std::process::id(),
            now()
        ));
        let (store, pending) = Store::open(&root, 3600).unwrap();
        assert!(pending.is_empty());
        assert_eq!(store.put("a", b"one").unwrap(), Admission::New);
        assert_eq!(store.put("b", b"two").unwrap(), Admission::New);
        assert_eq!(
            store.put("a", b"one").unwrap(),
            Admission::Same(Status::Queued)
        );
        assert_eq!(store.put("a", b"other").unwrap(), Admission::Conflict);
        store.set_running("b").unwrap();
        store
            .finish("a", Ok((b"%PDF", 1, "application/pdf")))
            .unwrap();
        drop(store);

        let (store, pending) = Store::open(&root, 3600).unwrap();
        assert_eq!(pending, ["b"]);
        assert_eq!(store.get("b").unwrap().status, Status::Queued);
        assert_eq!(store.request("b").unwrap(), b"two");
        let a = store.get("a").unwrap();
        assert_eq!(a.status, Status::Done);
        assert_eq!(a.sha256.as_deref(), Some(sha256_hex(b"%PDF").as_str()));
        assert_eq!(fs::read(store.output_path("a")).unwrap(), b"%PDF");
        drop(store);

        let (store, _) = Store::open(&root, 0).unwrap();
        assert!(store.get("a").is_none());
        assert_eq!(store.sweep(), 1);
        assert!(!store.output_path("a").exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
