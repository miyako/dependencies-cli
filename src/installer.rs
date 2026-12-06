use crate::archive::{safe_extract, sha256, sha256_file};
use crate::receipt::{safe_component_name, tree_sha256, Receipt, ReceiptComponent};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

const RECEIPT: &str = ".dependencies-cli.json";
const JOURNAL: &str = ".dependencies-cli.transaction.json";
const STAGE_PREFIX: &str = ".dependencies-cli-stage-";

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("installation conflict: {0}")]
    Conflict(String),
    #[error("invalid installation state: {0}")]
    Invalid(String),
    #[error("filesystem error: {0}")]
    Io(String),
    #[error("interrupted transaction requires manual recovery: {0}")]
    Recovery(String),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Journal {
    schema_version: u32,
    stage: String,
    target: String,
    old_tree: Option<String>,
    new_tree: String,
    old_receipt: Option<String>,
    new_receipt: String,
    #[serde(default)]
    no_receipt: bool,
}

pub struct Installer {
    components: PathBuf,
}

fn regular_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

fn present(path: &Path) -> Result<bool, InstallError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io(error)),
    }
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn file_digest(path: &Path) -> Result<Option<String>, InstallError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(InstallError::Io(error.to_string())),
        Ok(metadata) if !metadata.file_type().is_file() => Err(InstallError::Invalid(format!(
            "{} is not a regular file",
            path.display()
        ))),
        Ok(_) => sha256_file(path)
            .map(Some)
            .map_err(|error| InstallError::Io(error.to_string())),
    }
}

fn tree(path: &Path) -> Result<String, InstallError> {
    tree_sha256(path).map_err(InstallError::Invalid)
}

fn io(error: std::io::Error) -> InstallError {
    InstallError::Io(error.to_string())
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn rename_noreplace(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let source = CString::new(source.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    let target = CString::new(target.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_noreplace(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    let result = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileW(source.as_ptr(), target.as_ptr())
    };
    if result != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
fn rename_noreplace(_source: &Path, _target: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic no-replace rename unavailable",
    ))
}

impl Installer {
    pub fn new(components: &Path) -> Result<Self, InstallError> {
        if !components.exists() {
            fs::create_dir_all(components).map_err(io)?;
        }
        if !regular_dir(components) {
            return Err(InstallError::Invalid(
                "Components must be a directory, not a symlink".into(),
            ));
        }
        Ok(Self {
            components: components.to_path_buf(),
        })
    }

    fn lock(&self) -> Result<File, InstallError> {
        let path = self.components.join(".dependencies-cli.lock");
        if fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.file_type().is_file()) {
            return Err(InstallError::Invalid(
                "installation lock is not a regular file".into(),
            ));
        }
        let file = crate::safe_fs::open_lock(&path).map_err(io)?;
        file.lock_exclusive().map_err(io)?;
        Ok(file)
    }

    pub fn recover(&self) -> Result<(), InstallError> {
        let _lock = self.lock()?;
        self.recover_locked()
    }

    fn recover_locked(&self) -> Result<(), InstallError> {
        let journal_path = self.components.join(JOURNAL);
        let Some(_) = file_digest(&journal_path)? else {
            return Ok(());
        };
        let file = crate::safe_fs::open_regular(&journal_path).map_err(io)?;
        let mut bytes = Vec::new();
        file.take(64 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(io)?;
        if bytes.len() > 64 * 1024 {
            return Err(InstallError::Recovery("journal too large".into()));
        }
        let journal: Journal = serde_json::from_slice(&bytes)
            .map_err(|error| InstallError::Recovery(error.to_string()))?;
        if journal.schema_version != 1
            || !safe_component_name(&journal.target)
            || journal
                .stage
                .strip_prefix(STAGE_PREFIX)
                .is_none_or(|suffix| {
                    suffix.len() != 6 || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
            || !valid_digest(&journal.new_tree)
            || !valid_digest(&journal.new_receipt)
            || journal
                .old_tree
                .as_ref()
                .is_some_and(|digest| !valid_digest(digest))
            || journal
                .old_receipt
                .as_ref()
                .is_some_and(|digest| !valid_digest(digest))
        {
            return Err(InstallError::Recovery("invalid journal paths".into()));
        }
        let stage = self.components.join(&journal.stage);
        if !regular_dir(&stage) {
            return Err(InstallError::Recovery(
                "staging directory is missing or unsafe".into(),
            ));
        }
        let target = self.components.join(&journal.target);
        let old = stage.join("old");
        let new = stage.join("new");
        let receipt_hash = file_digest(&self.components.join(RECEIPT))?;
        let committed = if journal.no_receipt {
            if receipt_hash != journal.old_receipt {
                return Err(InstallError::Recovery(
                    "receipt changed while the transaction was in progress".into(),
                ));
            }
            match fs::symlink_metadata(stage.join("committed")) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(io(error)),
                Ok(metadata) if metadata.file_type().is_file() && metadata.len() == 64 => {
                    let mut marker = String::new();
                    crate::safe_fs::open_regular(&stage.join("committed"))
                        .map_err(io)?
                        .take(65)
                        .read_to_string(&mut marker)
                        .map_err(io)?;
                    if marker != journal.new_tree {
                        return Err(InstallError::Recovery(
                            "transaction commit marker does not match".into(),
                        ));
                    }
                    true
                }
                Ok(_) => {
                    return Err(InstallError::Recovery(
                        "invalid transaction commit marker".into(),
                    ))
                }
            }
        } else {
            receipt_hash.as_deref() == Some(journal.new_receipt.as_str())
        };
        if committed {
            if !regular_dir(&target) || tree(&target)? != journal.new_tree {
                return Err(InstallError::Recovery(
                    "receipt committed but component has changed; backup preserved".into(),
                ));
            }
            if present(&old)? {
                if !regular_dir(&old) || Some(tree(&old)?) != journal.old_tree {
                    return Err(InstallError::Recovery(
                        "backup changed; refusing to remove it".into(),
                    ));
                }
                fs::remove_dir_all(&old).map_err(io)?;
            }
            fs::remove_file(journal_path).map_err(io)?;
            fs::remove_dir_all(&stage).map_err(io)?;
            return Ok(());
        }
        if receipt_hash != journal.old_receipt {
            return Err(InstallError::Recovery(
                "receipt changed while the transaction was in progress".into(),
            ));
        }
        if present(&old)? {
            if !regular_dir(&old) {
                return Err(InstallError::Recovery("backup is not a directory".into()));
            }
            if present(&target)? {
                if !regular_dir(&target) || tree(&target)? != journal.new_tree || present(&new)? {
                    return Err(InstallError::Recovery(
                        "installed target changed; backup preserved".into(),
                    ));
                }
                rename_noreplace(&target, &new).map_err(io)?;
            }
            rename_noreplace(&old, &target).map_err(io)?;
        } else if journal.old_tree.is_some() {
            if !regular_dir(&target) || Some(tree(&target)?) != journal.old_tree || !present(&new)?
            {
                return Err(InstallError::Recovery(
                    "original target cannot be located safely".into(),
                ));
            }
        } else if present(&target)? {
            if !regular_dir(&target) || tree(&target)? != journal.new_tree || present(&new)? {
                return Err(InstallError::Recovery(
                    "new target changed; refusing to remove it".into(),
                ));
            }
            rename_noreplace(&target, &new).map_err(io)?;
        }
        fs::remove_file(journal_path).map_err(io)?;
        fs::remove_dir_all(&stage).map_err(io)?;
        Ok(())
    }

    /// Install one verified ZIP. An existing unowned or modified folder requires `force`.
    /// The caller supplies the target name; its 4D naming convention requires runtime evidence.
    pub fn install(
        &self,
        name: &str,
        target_name: &str,
        archive: &[u8],
        receipt: Receipt,
        component: ReceiptComponent,
        force: bool,
    ) -> Result<(), InstallError> {
        self.install_inner(name, target_name, archive, receipt, component, force, true)
    }

    pub fn install_without_receipt(
        &self,
        name: &str,
        target_name: &str,
        archive: &[u8],
        receipt: Receipt,
        component: ReceiptComponent,
        force: bool,
    ) -> Result<(), InstallError> {
        self.install_inner(name, target_name, archive, receipt, component, force, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn install_inner(
        &self,
        name: &str,
        target_name: &str,
        archive: &[u8],
        mut receipt: Receipt,
        mut component: ReceiptComponent,
        force: bool,
        write_receipt: bool,
    ) -> Result<(), InstallError> {
        let _lock = self.lock()?;
        self.recover_locked()?;
        if !safe_component_name(target_name)
            || name.is_empty()
            || component.installedBy != "dependencies-cli"
        {
            return Err(InstallError::Invalid(
                "invalid component name or ownership".into(),
            ));
        }
        if archive.len() as u64 != component.archiveSize
            || sha256(archive) != component.archiveSha256
        {
            return Err(InstallError::Invalid(
                "archive size or SHA-256 mismatch".into(),
            ));
        }
        let receipt_path = self.components.join(RECEIPT);
        let old_receipt = file_digest(&receipt_path)?;
        if old_receipt.is_some() {
            receipt = Receipt::load(&receipt_path)
                .map_err(|error| InstallError::Invalid(error.to_string()))?;
        }
        if receipt.components.iter().any(|(other, entry)| {
            other != name && entry.installedPath.eq_ignore_ascii_case(target_name)
        }) {
            return Err(InstallError::Conflict(
                "another managed component owns this target".into(),
            ));
        }
        let target = self.components.join(target_name);
        let old_tree = match fs::symlink_metadata(&target) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(io(error)),
            Ok(metadata) if !metadata.file_type().is_dir() => {
                return Err(InstallError::Conflict(
                    "target is not a regular directory".into(),
                ))
            }
            Ok(_) => {
                let digest = tree(&target)?;
                let owned = receipt.components.get(name).is_some_and(|entry| {
                    entry.installedPath == target_name
                        && entry.installedTreeSha256 == digest
                        && entry.installedBy == "dependencies-cli"
                });
                if !owned && !force {
                    return Err(InstallError::Conflict(
                        "existing target is unmanaged or modified; use --force to replace it"
                            .into(),
                    ));
                }
                Some(digest)
            }
        };
        let stage = tempfile::Builder::new()
            .prefix(STAGE_PREFIX)
            .tempdir_in(&self.components)
            .map_err(io)?;
        let archive_path = stage.path().join("archive.zip");
        fs::write(&archive_path, archive).map_err(io)?;
        let root = safe_extract(&archive_path, &stage.path().join("extract"))
            .map_err(|error| InstallError::Invalid(error.to_string()))?;
        let new_tree = tree(&root)?;
        fs::rename(&root, stage.path().join("new")).map_err(io)?;
        component.installedPath = target_name.into();
        component.installedTreeSha256 = new_tree.clone();
        receipt.components.insert(name.into(), component);
        receipt
            .validate()
            .map_err(|error| InstallError::Invalid(error.to_string()))?;
        let receipt_bytes = serde_json::to_vec_pretty(&receipt)
            .map_err(|error| InstallError::Invalid(error.to_string()))?;
        let new_receipt = sha256(&receipt_bytes);
        let stage_name = stage
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| InstallError::Invalid("invalid staging name".into()))?
            .to_string();
        let journal = Journal {
            schema_version: 1,
            stage: stage_name,
            target: target_name.into(),
            old_tree,
            new_tree,
            old_receipt,
            new_receipt,
            no_receipt: !write_receipt,
        };
        let journal_path = self.components.join(JOURNAL);
        let mut file = tempfile::NamedTempFile::new_in(&self.components).map_err(io)?;
        serde_json::to_writer(&mut file, &journal)
            .map_err(|error| InstallError::Io(error.to_string()))?;
        file.flush()
            .and_then(|_| file.as_file_mut().sync_all())
            .map_err(io)?;
        let stage_path = stage.keep();
        if let Err(error) = file.persist_noclobber(&journal_path) {
            fs::remove_dir_all(&stage_path).map_err(io)?;
            return Err(InstallError::Io(error.error.to_string()));
        }
        let operation = (|| {
            if file_digest(&receipt_path)? != journal.old_receipt {
                return Err(InstallError::Conflict(
                    "receipt changed during installation".into(),
                ));
            }
            if journal.old_tree.is_some() {
                rename_noreplace(&target, &stage_path.join("old")).map_err(io)?;
                if Some(tree(&stage_path.join("old"))?) != journal.old_tree {
                    return Err(InstallError::Conflict(
                        "target changed during installation".into(),
                    ));
                }
            }
            rename_noreplace(&stage_path.join("new"), &target).map_err(io)?;
            if file_digest(&receipt_path)? != journal.old_receipt {
                return Err(InstallError::Conflict(
                    "receipt changed during installation".into(),
                ));
            }
            if write_receipt {
                Receipt::write_atomic(&receipt_path, &receipt)
                    .map_err(|error| InstallError::Io(error.to_string()))?;
            } else {
                let mut marker = tempfile::NamedTempFile::new_in(&stage_path).map_err(io)?;
                marker
                    .write_all(journal.new_tree.as_bytes())
                    .and_then(|_| marker.as_file_mut().sync_all())
                    .map_err(io)?;
                marker
                    .persist_noclobber(stage_path.join("committed"))
                    .map_err(|error| io(error.error))?;
            }
            Ok(())
        })();
        let recovery = self.recover_locked();
        match (operation, recovery) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) => Err(error),
            (_, Err(error)) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn archive(content: &[u8]) -> Vec<u8> {
        let mut buffer = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buffer);
            let options = zip::write::SimpleFileOptions::default();
            writer
                .start_file("component.4dbase/Project/c.4DProject", options)
                .unwrap();
            writer.write_all(b"{}").unwrap();
            writer.start_file("component.4dbase/data", options).unwrap();
            writer.write_all(content).unwrap();
            writer.finish().unwrap();
        }
        buffer.into_inner()
    }

    fn receipt() -> Receipt {
        Receipt {
            schemaVersion: 1,
            toolVersion: "0.1.0".into(),
            package: json!({}),
            runtime: json!({}),
            components: BTreeMap::new(),
        }
    }

    fn component(data: &[u8]) -> ReceiptComponent {
        ReceiptComponent {
            provider: "github".into(),
            repository: "o/r".into(),
            host: None,
            tag: "v1".into(),
            declaration: None,
            dependencies: None,
            archiveSha256: sha256(data),
            archiveSize: data.len() as u64,
            installedPath: String::new(),
            installedTreeSha256: String::new(),
            primary: true,
            installedBy: "dependencies-cli".into(),
        }
    }

    #[test]
    fn installs_and_updates_owned_component_without_pruning() {
        let temp = tempfile::tempdir().unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let first = archive(b"one");
        installer
            .install("c", "c.4dbase", &first, receipt(), component(&first), false)
            .unwrap();
        fs::create_dir(temp.path().join("unrelated")).unwrap();
        let second = archive(b"two");
        installer
            .install(
                "c",
                "c.4dbase",
                &second,
                receipt(),
                component(&second),
                false,
            )
            .unwrap();
        assert_eq!(fs::read(temp.path().join("c.4dbase/data")).unwrap(), b"two");
        assert!(temp.path().join("unrelated").exists());
        let loaded = Receipt::load(&temp.path().join(RECEIPT)).unwrap();
        assert!(loaded.verify(temp.path()).is_empty());
        assert!(!temp.path().join(JOURNAL).exists());
    }

    #[test]
    fn unmanaged_and_modified_components_need_force() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("c.4dbase");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("data"), b"manual").unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let data = archive(b"new");
        assert!(matches!(
            installer.install("c", "c.4dbase", &data, receipt(), component(&data), false),
            Err(InstallError::Conflict(_))
        ));
        assert_eq!(fs::read(target.join("data")).unwrap(), b"manual");
        installer
            .install("c", "c.4dbase", &data, receipt(), component(&data), true)
            .unwrap();
        fs::write(target.join("data"), b"modified").unwrap();
        assert!(matches!(
            installer.install("c", "c.4dbase", &data, receipt(), component(&data), false),
            Err(InstallError::Conflict(_))
        ));
        assert_eq!(fs::read(target.join("data")).unwrap(), b"modified");
    }

    #[test]
    fn rejects_bad_archive_before_replacing_target() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("c.4dbase");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("data"), b"manual").unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let bad = b"not a zip";
        assert!(installer
            .install("c", "c.4dbase", bad, receipt(), component(bad), true)
            .is_err());
        assert_eq!(fs::read(target.join("data")).unwrap(), b"manual");
        assert!(!temp.path().join(JOURNAL).exists());
    }

    #[test]
    fn recovery_restores_backup_when_receipt_not_committed() {
        let temp = tempfile::tempdir().unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let target = temp.path().join("c.4dbase");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("data"), b"old").unwrap();
        let old_tree = tree(&target).unwrap();
        let stage = temp.path().join(format!("{STAGE_PREFIX}test00"));
        fs::create_dir(&stage).unwrap();
        let new = stage.join("new");
        fs::create_dir(&new).unwrap();
        fs::write(new.join("data"), b"new").unwrap();
        let new_tree = tree(&new).unwrap();
        rename_noreplace(&target, &stage.join("old")).unwrap();
        rename_noreplace(&new, &target).unwrap();
        let journal = Journal {
            schema_version: 1,
            stage: stage.file_name().unwrap().to_str().unwrap().into(),
            target: "c.4dbase".into(),
            old_tree: Some(old_tree),
            new_tree,
            old_receipt: None,
            new_receipt: "1".repeat(64),
            no_receipt: false,
        };
        fs::write(
            temp.path().join(JOURNAL),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        installer.recover().unwrap();
        assert_eq!(fs::read(target.join("data")).unwrap(), b"old");
        assert!(!stage.exists());
        assert!(!temp.path().join(JOURNAL).exists());
    }

    #[test]
    fn recovery_preserves_backup_if_published_target_changed() {
        let temp = tempfile::tempdir().unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let target = temp.path().join("c.4dbase");
        let stage = temp.path().join(format!("{STAGE_PREFIX}test00"));
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("old")).unwrap();
        fs::write(stage.join("old/data"), b"old").unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("data"), b"user modification").unwrap();
        let journal = Journal {
            schema_version: 1,
            stage: stage.file_name().unwrap().to_str().unwrap().into(),
            target: "c.4dbase".into(),
            old_tree: Some(tree(&stage.join("old")).unwrap()),
            new_tree: "1".repeat(64),
            old_receipt: None,
            new_receipt: "2".repeat(64),
            no_receipt: false,
        };
        fs::write(
            temp.path().join(JOURNAL),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            installer.recover(),
            Err(InstallError::Recovery(_))
        ));
        assert_eq!(fs::read(stage.join("old/data")).unwrap(), b"old");
        assert_eq!(fs::read(target.join("data")).unwrap(), b"user modification");
    }

    #[test]
    fn recovery_finishes_a_committed_receipt_transaction() {
        let temp = tempfile::tempdir().unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let target = temp.path().join("c.4dbase");
        let stage = temp.path().join(format!("{STAGE_PREFIX}test00"));
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("old")).unwrap();
        fs::write(stage.join("old/data"), b"old").unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("data"), b"new").unwrap();
        fs::write(temp.path().join(RECEIPT), b"committed receipt bytes").unwrap();
        let journal = Journal {
            schema_version: 1,
            stage: stage.file_name().unwrap().to_str().unwrap().into(),
            target: "c.4dbase".into(),
            old_tree: Some(tree(&stage.join("old")).unwrap()),
            new_tree: tree(&target).unwrap(),
            old_receipt: None,
            new_receipt: sha256(b"committed receipt bytes"),
            no_receipt: false,
        };
        fs::write(
            temp.path().join(JOURNAL),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        installer.recover().unwrap();
        assert_eq!(fs::read(target.join("data")).unwrap(), b"new");
        assert!(!stage.exists());
        assert!(!temp.path().join(JOURNAL).exists());
    }

    #[test]
    fn recovery_refuses_changed_receipt_and_keeps_backup() {
        let temp = tempfile::tempdir().unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let stage = temp.path().join(format!("{STAGE_PREFIX}test00"));
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("old")).unwrap();
        fs::write(stage.join("old/data"), b"old").unwrap();
        fs::write(temp.path().join(RECEIPT), b"external change").unwrap();
        let journal = Journal {
            schema_version: 1,
            stage: stage.file_name().unwrap().to_str().unwrap().into(),
            target: "c.4dbase".into(),
            old_tree: Some(tree(&stage.join("old")).unwrap()),
            new_tree: "1".repeat(64),
            old_receipt: Some("2".repeat(64)),
            new_receipt: "3".repeat(64),
            no_receipt: false,
        };
        fs::write(
            temp.path().join(JOURNAL),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            installer.recover(),
            Err(InstallError::Recovery(_))
        ));
        assert_eq!(fs::read(stage.join("old/data")).unwrap(), b"old");
        assert_eq!(
            fs::read(temp.path().join(RECEIPT)).unwrap(),
            b"external change"
        );
    }

    #[test]
    fn no_receipt_recovery_uses_commit_marker_to_choose_rollback_or_commit() {
        for committed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let installer = Installer::new(temp.path()).unwrap();
            let target = temp.path().join("c.4dbase");
            let stage = temp.path().join(format!("{STAGE_PREFIX}test00"));
            fs::create_dir(&stage).unwrap();
            fs::create_dir(stage.join("old")).unwrap();
            fs::write(stage.join("old/data"), b"old").unwrap();
            fs::create_dir(&target).unwrap();
            fs::write(target.join("data"), b"new").unwrap();
            let journal = Journal {
                schema_version: 1,
                stage: stage.file_name().unwrap().to_str().unwrap().into(),
                target: "c.4dbase".into(),
                old_tree: Some(tree(&stage.join("old")).unwrap()),
                new_tree: tree(&target).unwrap(),
                old_receipt: None,
                new_receipt: "1".repeat(64),
                no_receipt: true,
            };
            fs::write(
                temp.path().join(JOURNAL),
                serde_json::to_vec(&journal).unwrap(),
            )
            .unwrap();
            if committed {
                fs::write(stage.join("committed"), &journal.new_tree).unwrap();
            }
            installer.recover().unwrap();
            assert_eq!(
                fs::read(target.join("data")).unwrap(),
                if committed { b"new" } else { b"old" }
            );
            assert!(!temp.path().join(RECEIPT).exists());
        }
    }

    #[test]
    fn no_replace_rename_preserves_existing_directory() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("source")).unwrap();
        fs::create_dir(temp.path().join("destination")).unwrap();
        assert!(rename_noreplace(
            &temp.path().join("source"),
            &temp.path().join("destination")
        )
        .is_err());
        assert!(temp.path().join("source").is_dir());
        assert!(temp.path().join("destination").is_dir());
    }
}
