use crate::archive::{sha256, sha256_file, MAX_ARCHIVE};
use fs2::FileExt;
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

const MARKER: &str = ".dependencies-cli-cache.json";

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("invalid cache: {0}")]
    Invalid(String),
    #[error("cache miss: {0}")]
    Miss(String),
    #[error("cached archive integrity mismatch")]
    Integrity,
    #[error("cache filesystem error: {0}")]
    Io(String),
}

pub struct Cache {
    root: PathBuf,
}

fn digest_valid(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn regular_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

impl Cache {
    /// Create a new cache only in an empty directory, or reopen a marked cache.
    pub fn open(root: &Path) -> Result<Self, CacheError> {
        if !root.exists() {
            fs::create_dir_all(root).map_err(|error| CacheError::Io(error.to_string()))?;
        }
        if !regular_dir(root) {
            return Err(CacheError::Invalid(
                "cache root must be a directory, not a symlink".into(),
            ));
        }
        let marker = root.join(MARKER);
        if !marker.exists() {
            if fs::read_dir(root)
                .map_err(|error| CacheError::Io(error.to_string()))?
                .next()
                .is_some()
            {
                return Err(CacheError::Invalid(
                    "refusing to initialise a nonempty unmarked cache".into(),
                ));
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)
                .map_err(|error| CacheError::Io(error.to_string()))?;
            file.write_all(b"{\"schemaVersion\":1}")
                .and_then(|_| file.sync_all())
                .map_err(|error| CacheError::Io(error.to_string()))?;
        }
        let archives = root.join("archives");
        if !archives.exists() {
            fs::create_dir(&archives).map_err(|error| CacheError::Io(error.to_string()))?;
        }
        Self::open_existing(root)
    }

    /// Open an existing cache without creating or changing any files.
    pub fn open_existing(root: &Path) -> Result<Self, CacheError> {
        if !regular_dir(root) {
            return Err(CacheError::Invalid(
                "cache root must be a directory, not a symlink".into(),
            ));
        }
        let marker = root.join(MARKER);
        let metadata =
            fs::symlink_metadata(&marker).map_err(|error| CacheError::Io(error.to_string()))?;
        if !metadata.file_type().is_file() || metadata.len() > 4096 {
            return Err(CacheError::Invalid(
                "cache marker must be a regular file".into(),
            ));
        }
        let file = crate::safe_fs::open_regular(&marker)
            .map_err(|error| CacheError::Io(error.to_string()))?;
        let mut bytes = Vec::new();
        file.take(4097)
            .read_to_end(&mut bytes)
            .map_err(|error| CacheError::Io(error.to_string()))?;
        if bytes.len() > 4096 {
            return Err(CacheError::Invalid(
                "cache marker exceeds size limit".into(),
            ));
        }
        let marker: Value = serde_json::from_slice(&bytes)
            .map_err(|error| CacheError::Invalid(error.to_string()))?;
        if marker["schemaVersion"] != 1 {
            return Err(CacheError::Invalid("unsupported cache marker".into()));
        }
        let archives = root.join("archives");
        if !regular_dir(&archives) {
            return Err(CacheError::Invalid(
                "archive directory must not be a symlink".into(),
            ));
        }
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    fn lock(&self) -> Result<File, CacheError> {
        let path = self.root.join(".lock");
        if fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.file_type().is_file()) {
            return Err(CacheError::Invalid(
                "cache lock must be a regular file".into(),
            ));
        }
        let file =
            crate::safe_fs::open_lock(&path).map_err(|error| CacheError::Io(error.to_string()))?;
        file.lock_exclusive()
            .map_err(|error| CacheError::Io(error.to_string()))?;
        Ok(file)
    }

    fn archive(&self, digest: &str) -> Result<PathBuf, CacheError> {
        if !digest_valid(digest) {
            return Err(CacheError::Invalid("invalid SHA-256 identity".into()));
        }
        Ok(self.root.join("archives").join(format!("{digest}.zip")))
    }

    pub fn store(&self, bytes: &[u8]) -> Result<String, CacheError> {
        if bytes.len() as u64 > MAX_ARCHIVE {
            return Err(CacheError::Invalid("archive exceeds size limit".into()));
        }
        let _lock = self.lock()?;
        let digest = sha256(bytes);
        let target = self.archive(&digest)?;
        if target.exists() {
            match self.verify_path(&target, &digest) {
                Ok(()) => return Ok(digest),
                Err(CacheError::Integrity)
                    if fs::symlink_metadata(&target)
                        .is_ok_and(|metadata| metadata.file_type().is_file()) =>
                {
                    fs::remove_file(&target).map_err(|error| CacheError::Io(error.to_string()))?;
                }
                Err(error) => return Err(error),
            }
        }
        let mut file = tempfile::NamedTempFile::new_in(self.root.join("archives"))
            .map_err(|error| CacheError::Io(error.to_string()))?;
        file.write_all(bytes)
            .and_then(|_| file.as_file_mut().sync_all())
            .map_err(|error| CacheError::Io(error.to_string()))?;
        file.persist_noclobber(target)
            .map_err(|error| CacheError::Io(error.error.to_string()))?;
        Ok(digest)
    }

    fn verify_path(&self, path: &Path, digest: &str) -> Result<(), CacheError> {
        let metadata = fs::symlink_metadata(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CacheError::Miss(digest.into())
            } else {
                CacheError::Io(error.to_string())
            }
        })?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_ARCHIVE {
            return Err(CacheError::Integrity);
        }
        let actual = sha256_file(path).map_err(|error| CacheError::Io(error.to_string()))?;
        if actual != digest {
            return Err(CacheError::Integrity);
        }
        Ok(())
    }

    /// Re-hash every read; a filename alone is not evidence of integrity.
    pub fn read(&self, digest: &str) -> Result<Vec<u8>, CacheError> {
        let _lock = self.lock()?;
        self.read_without_writes(digest)
    }

    /// Validate a cached archive without creating a lock or changing the cache.
    pub fn read_without_writes(&self, digest: &str) -> Result<Vec<u8>, CacheError> {
        let path = self.archive(digest)?;
        self.verify_path(&path, digest)?;
        let file = crate::safe_fs::open_regular(&path)
            .map_err(|error| CacheError::Io(error.to_string()))?;
        let mut bytes = Vec::new();
        file.take(MAX_ARCHIVE + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| CacheError::Io(error.to_string()))?;
        if bytes.len() as u64 > MAX_ARCHIVE {
            return Err(CacheError::Integrity);
        }
        if sha256(&bytes) != digest {
            return Err(CacheError::Integrity);
        }
        Ok(bytes)
    }

    /// Only remove regular archive files whose names have the content-addressed format.
    pub fn clean(&self, dry_run: bool, yes: bool) -> Result<Value, CacheError> {
        if !dry_run && !yes {
            return Err(CacheError::Invalid("cache cleanup requires --yes".into()));
        }
        let _lock = if dry_run { None } else { Some(self.lock()?) };
        let mut removed = Vec::new();
        let archive_dir = self.root.join("archives");
        for entry in
            fs::read_dir(&archive_dir).map_err(|error| CacheError::Io(error.to_string()))?
        {
            let entry = entry.map_err(|error| CacheError::Io(error.to_string()))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(digest) = name
                .strip_suffix(".zip")
                .filter(|digest| digest_valid(digest))
            else {
                continue;
            };
            let path = self.archive(digest)?;
            let metadata =
                fs::symlink_metadata(&path).map_err(|error| CacheError::Io(error.to_string()))?;
            if !metadata.file_type().is_file() {
                return Err(CacheError::Invalid(format!(
                    "refusing non-regular cache entry {name}"
                )));
            }
            if !dry_run {
                fs::remove_file(&path).map_err(|error| CacheError::Io(error.to_string()))?;
            }
            removed.push(name.to_string());
        }
        removed.sort();
        Ok(json!({"schemaVersion":1,"command":"clean-cache","removed":removed,"dryRun":dry_run}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rehashes_cache_hits_and_rejects_tampering() {
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(&temp.path().join("cache")).unwrap();
        let digest = cache.store(b"archive").unwrap();
        assert_eq!(cache.read(&digest).unwrap(), b"archive");
        fs::write(cache.archive(&digest).unwrap(), b"tampered").unwrap();
        assert!(matches!(cache.read(&digest), Err(CacheError::Integrity)));
        assert!(matches!(
            cache.read(&"0".repeat(64)),
            Err(CacheError::Miss(_))
        ));
        assert!(cache.read("../bad").is_err());
    }

    #[test]
    fn cleanup_preserves_unrelated_files_and_requires_confirmation() {
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(&temp.path().join("cache")).unwrap();
        let digest = cache.store(b"archive").unwrap();
        fs::write(cache.root.join("archives/user-data"), b"keep").unwrap();
        assert!(cache.clean(false, false).is_err());
        cache.clean(true, false).unwrap();
        assert!(cache.archive(&digest).unwrap().exists());
        cache.clean(false, true).unwrap();
        assert!(!cache.archive(&digest).unwrap().exists());
        assert_eq!(
            fs::read(cache.root.join("archives/user-data")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn refuses_unmarked_nonempty_directory() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("user-data"), b"keep").unwrap();
        assert!(Cache::open(temp.path()).is_err());
        assert_eq!(fs::read(temp.path().join("user-data")).unwrap(), b"keep");
    }

    #[test]
    fn dry_run_does_not_create_lock_file() {
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(&temp.path().join("cache")).unwrap();
        cache.clean(true, false).unwrap();
        assert!(!cache.root.join(".lock").exists());
    }

    #[test]
    fn concurrent_stores_leave_one_verified_archive() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cache");
        Cache::open(&root).unwrap();
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let root = root.clone();
                std::thread::spawn(move || Cache::open(&root).unwrap().store(b"same").unwrap())
            })
            .collect();
        let digests: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert!(digests.iter().all(|digest| digest == &digests[0]));
        assert_eq!(
            Cache::open(&root).unwrap().read(&digests[0]).unwrap(),
            b"same"
        );
    }
}
