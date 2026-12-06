use crate::archive::{sha256, MAX_ARCHIVE};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::Dir;
use fs2::FileExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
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
    directory: Dir,
    archives: Dir,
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
        let directory = crate::safe_fs::open_or_create_directory(root)
            .map_err(|error| CacheError::Io(error.to_string()))?;
        let marker_missing = match directory.symlink_metadata(MARKER) {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(CacheError::Io(error.to_string())),
        };
        if marker_missing {
            if directory
                .entries()
                .map_err(|error| CacheError::Io(error.to_string()))?
                .next()
                .transpose()
                .map_err(|error| CacheError::Io(error.to_string()))?
                .is_some()
            {
                return Err(CacheError::Invalid(
                    "refusing to initialise a nonempty unmarked cache".into(),
                ));
            }
            let mut options = cap_std::fs::OpenOptions::new();
            options
                .write(true)
                .create_new(true)
                .follow(FollowSymlinks::No);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = directory
                .open_with(MARKER, &options)
                .map_err(|error| CacheError::Io(error.to_string()))?;
            file.write_all(b"{\"schemaVersion\":1}")
                .and_then(|_| file.sync_all())
                .map_err(|error| CacheError::Io(error.to_string()))?;
        }
        Self::validate_marker(&directory)?;
        match directory.open_dir_nofollow("archives") {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                directory
                    .create_dir("archives")
                    .map_err(|error| CacheError::Io(error.to_string()))?;
            }
            Err(error) => return Err(CacheError::Invalid(error.to_string())),
        }
        Self::from_directory(root, directory)
    }

    /// Open an existing cache without creating or changing any files.
    pub fn open_existing(root: &Path) -> Result<Self, CacheError> {
        if !regular_dir(root) {
            return Err(CacheError::Invalid(
                "cache root must be a directory, not a symlink".into(),
            ));
        }
        let directory = crate::safe_fs::open_directory(root)
            .map_err(|error| CacheError::Io(error.to_string()))?;
        Self::from_directory(root, directory)
    }

    fn from_directory(root: &Path, directory: Dir) -> Result<Self, CacheError> {
        Self::validate_marker(&directory)?;
        let archives = directory
            .open_dir_nofollow("archives")
            .map_err(|error| CacheError::Invalid(error.to_string()))?;
        Ok(Self {
            root: root.to_path_buf(),
            directory,
            archives,
        })
    }

    fn validate_marker(directory: &Dir) -> Result<(), CacheError> {
        let marker = Path::new(MARKER);
        let metadata = directory
            .symlink_metadata(marker)
            .map_err(|error| CacheError::Io(error.to_string()))?;
        if !metadata.file_type().is_file() || metadata.len() > 4096 {
            return Err(CacheError::Invalid(
                "cache marker must be a regular file".into(),
            ));
        }
        let file = crate::safe_fs::open_regular_at(directory, marker)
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
        Ok(())
    }

    fn lock(&self) -> Result<File, CacheError> {
        let file = crate::safe_fs::open_lock_at(&self.directory, Path::new(".lock"))
            .map_err(|error| CacheError::Io(format!("open cache lock: {error}")))?;
        file.lock_exclusive()
            .map_err(|error| CacheError::Io(error.to_string()))?;
        Ok(file)
    }

    fn archive_name(&self, digest: &str) -> Result<String, CacheError> {
        if !digest_valid(digest) {
            return Err(CacheError::Invalid("invalid SHA-256 identity".into()));
        }
        Ok(format!("{digest}.zip"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn store(&self, bytes: &[u8]) -> Result<String, CacheError> {
        if bytes.len() as u64 > MAX_ARCHIVE {
            return Err(CacheError::Invalid("archive exceeds size limit".into()));
        }
        let _lock = self.lock()?;
        let digest = sha256(bytes);
        let target = self.archive_name(&digest)?;
        match self.verify_path(&target, &digest) {
            Ok(()) => return Ok(digest),
            Err(CacheError::Miss(_)) => {}
            Err(CacheError::Integrity)
                if self
                    .archives
                    .symlink_metadata(&target)
                    .is_ok_and(|metadata| metadata.file_type().is_file()) =>
            {
                self.archives
                    .remove_file(&target)
                    .map_err(|error| CacheError::Io(error.to_string()))?;
            }
            Err(error) => return Err(error),
        }
        let temporary = crate::safe_fs::random_name(".dependencies-cli-cache-")
            .map_err(|error| CacheError::Io(error.to_string()))?;
        let mut options = cap_std::fs::OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = self
            .archives
            .open_with(&temporary, &options)
            .map_err(|error| CacheError::Io(format!("create cache temporary file: {error}")))?;
        let result = file.write_all(bytes).and_then(|_| file.sync_all());
        drop(file);
        let result = result.and_then(|_| {
            crate::safe_fs::rename_noreplace(&self.archives, &temporary, &self.archives, &target)
        });
        if let Err(error) = result {
            self.archives.remove_file(&temporary).map_err(|cleanup| {
                CacheError::Io(format!("remove cache temporary file: {cleanup}"))
            })?;
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                self.verify_path(&target, &digest)?;
            } else {
                return Err(CacheError::Io(format!("publish cache archive: {error}")));
            }
        }
        Ok(digest)
    }

    fn verify_path(&self, name: &str, digest: &str) -> Result<(), CacheError> {
        let metadata = self.archives.symlink_metadata(name).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CacheError::Miss(digest.into())
            } else {
                CacheError::Io(error.to_string())
            }
        })?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_ARCHIVE {
            return Err(CacheError::Integrity);
        }
        let mut file = crate::safe_fs::open_regular_at(&self.archives, Path::new(name))
            .map_err(|error| CacheError::Io(format!("open cache archive: {error}")))?;
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 65536];
        let mut total = 0u64;
        loop {
            let count = file
                .read(&mut buffer)
                .map_err(|error| CacheError::Io(error.to_string()))?;
            if count == 0 {
                break;
            }
            total = total
                .checked_add(count as u64)
                .ok_or(CacheError::Integrity)?;
            if total > MAX_ARCHIVE {
                return Err(CacheError::Integrity);
            }
            hash.update(&buffer[..count]);
        }
        let actual = hex::encode(hash.finalize());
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
        let name = self.archive_name(digest)?;
        let metadata = self.archives.symlink_metadata(&name).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CacheError::Miss(digest.into())
            } else {
                CacheError::Io(error.to_string())
            }
        })?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_ARCHIVE {
            return Err(CacheError::Integrity);
        }
        let file =
            crate::safe_fs::open_regular_at(&self.archives, Path::new(&name)).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    CacheError::Miss(digest.into())
                } else {
                    CacheError::Io(error.to_string())
                }
            })?;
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
        for entry in self
            .archives
            .entries()
            .map_err(|error| CacheError::Io(error.to_string()))?
        {
            let entry = entry.map_err(|error| CacheError::Io(error.to_string()))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(_digest) = name
                .strip_suffix(".zip")
                .filter(|digest| digest_valid(digest))
            else {
                continue;
            };
            let metadata = self
                .archives
                .symlink_metadata(name)
                .map_err(|error| CacheError::Io(error.to_string()))?;
            if !metadata.file_type().is_file() {
                return Err(CacheError::Invalid(format!(
                    "refusing non-regular cache entry {name}"
                )));
            }
            if !dry_run {
                self.archives
                    .remove_file(name)
                    .map_err(|error| CacheError::Io(error.to_string()))?;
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
        fs::write(
            cache
                .root
                .join("archives")
                .join(cache.archive_name(&digest).unwrap()),
            b"tampered",
        )
        .unwrap();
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
        assert!(cache
            .root
            .join("archives")
            .join(cache.archive_name(&digest).unwrap())
            .exists());
        cache.clean(false, true).unwrap();
        assert!(!cache
            .root
            .join("archives")
            .join(cache.archive_name(&digest).unwrap())
            .exists());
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
                std::thread::spawn(move || {
                    Cache::open(&root)
                        .expect("open cache")
                        .store(b"same")
                        .expect("store cache entry")
                })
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

    #[cfg(unix)]
    #[test]
    fn cleanup_and_store_remain_inside_opened_cache_when_paths_are_swapped() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cache");
        let moved = temp.path().join("moved");
        let decoy = temp.path().join("decoy");
        let cache = Cache::open(&root).unwrap();
        let digest = cache.store(b"original").unwrap();
        let archive = format!("{digest}.zip");
        fs::create_dir_all(decoy.join("archives")).unwrap();
        fs::write(decoy.join("archives").join(&archive), b"decoy").unwrap();
        fs::rename(&root, &moved).unwrap();
        symlink(&decoy, &root).unwrap();
        cache.clean(false, true).unwrap();
        assert_eq!(
            fs::read(decoy.join("archives").join(&archive)).unwrap(),
            b"decoy"
        );
        assert!(!moved.join("archives").join(&archive).exists());
        let new_digest = cache.store(b"new").unwrap();
        assert!(moved
            .join("archives")
            .join(format!("{new_digest}.zip"))
            .exists());
        assert!(!decoy
            .join("archives")
            .join(format!("{new_digest}.zip"))
            .exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_archive_without_reading_its_target() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(&temp.path().join("cache")).unwrap();
        let digest = cache.store(b"archive").unwrap();
        let path = cache
            .root
            .join("archives")
            .join(cache.archive_name(&digest).unwrap());
        let outside = temp.path().join("outside");
        fs::write(&outside, b"outside").unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&outside, &path).unwrap();
        assert!(matches!(cache.read(&digest), Err(CacheError::Integrity)));
        assert_eq!(fs::read(outside).unwrap(), b"outside");
    }
}
