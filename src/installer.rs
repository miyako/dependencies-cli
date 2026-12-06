use crate::archive::{safe_extract_bytes, sha256};
use crate::receipt::{safe_component_name, tree_sha256_dir, Receipt, ReceiptComponent};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::Dir;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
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
    #[serde(default)]
    receipt_transaction: bool,
}

pub struct Installer {
    directory: Dir,
}

fn present(directory: &Dir, name: &str) -> Result<bool, InstallError> {
    match directory.symlink_metadata(name) {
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

fn file_digest(directory: &Dir, name: &str) -> Result<Option<String>, InstallError> {
    match directory.symlink_metadata(name) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(InstallError::Io(error.to_string())),
        Ok(metadata) if !metadata.file_type().is_file() => Err(InstallError::Invalid(format!(
            "{} is not a regular file",
            name
        ))),
        Ok(_) => {
            let mut file =
                crate::safe_fs::open_regular_at(directory, Path::new(name)).map_err(io)?;
            let mut hasher = Sha256::new();
            let mut buffer = [0u8; 65536];
            let mut total = 0u64;
            loop {
                let count = file.read(&mut buffer).map_err(io)?;
                if count == 0 {
                    break;
                }
                total = total
                    .checked_add(count as u64)
                    .ok_or_else(|| InstallError::Invalid("file size overflow".into()))?;
                if total > 16 * 1024 * 1024 {
                    return Err(InstallError::Invalid(
                        "transaction file exceeds size limit".into(),
                    ));
                }
                hasher.update(&buffer[..count]);
            }
            Ok(Some(hex::encode(hasher.finalize())))
        }
    }
}

fn tree(directory: &Dir, name: &str) -> Result<String, InstallError> {
    let child = directory.open_dir_nofollow(name).map_err(io)?;
    tree_sha256_dir(&child).map_err(InstallError::Invalid)
}

fn io(error: std::io::Error) -> InstallError {
    InstallError::Io(error.to_string())
}

fn write_new(directory: &Dir, name: &str, bytes: &[u8]) -> Result<(), InstallError> {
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
    let mut file = directory.open_with(name, &options).map_err(io)?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(io)
}

fn publish_file(directory: &Dir, name: &str, bytes: &[u8]) -> Result<(), InstallError> {
    let temporary = crate::safe_fs::random_name(".dependencies-cli-tmp-").map_err(io)?;
    if let Err(error) = write_new(directory, &temporary, bytes) {
        if present(directory, &temporary)? {
            directory.remove_file(&temporary).map_err(io)?;
        }
        return Err(error);
    }
    if let Err(error) = crate::safe_fs::rename_noreplace(directory, &temporary, directory, name) {
        directory.remove_file(&temporary).map_err(io)?;
        return Err(io(error));
    }
    Ok(())
}

fn validate_stage_cleanup(stage: &Dir, journal: &Journal) -> Result<(), InstallError> {
    for entry in stage.entries().map_err(io)? {
        let entry = entry.map_err(io)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| InstallError::Recovery("non-UTF-8 staging entry".into()))?;
        let valid = match name.as_str() {
            "new" => tree(stage, "new")? == journal.new_tree,
            "old" => Some(tree(stage, "old")?) == journal.old_tree,
            "receipt.new" if journal.receipt_transaction => {
                file_digest(stage, "receipt.new")?.as_deref() == Some(journal.new_receipt.as_str())
            }
            "old-receipt" if journal.receipt_transaction => {
                file_digest(stage, "old-receipt")? == journal.old_receipt
            }
            "committed" if journal.no_receipt => {
                file_digest(stage, "committed")?.as_deref()
                    == Some(sha256(journal.new_tree.as_bytes()).as_str())
            }
            "archive.zip" if !journal.receipt_transaction => stage
                .symlink_metadata("archive.zip")
                .map_err(io)?
                .file_type()
                .is_file(),
            "extract" if !journal.receipt_transaction => {
                let extract = stage.open_dir_nofollow("extract").map_err(io)?;
                extract
                    .entries()
                    .map_err(io)?
                    .next()
                    .transpose()
                    .map_err(io)?
                    .is_none()
            }
            _ => false,
        };
        if !valid {
            return Err(InstallError::Recovery(format!(
                "staging entry {name:?} changed or is not owned; refusing cleanup"
            )));
        }
    }
    Ok(())
}

impl Installer {
    pub fn new(components: &Path) -> Result<Self, InstallError> {
        let directory = crate::safe_fs::open_or_create_directory(components).map_err(io)?;
        Ok(Self { directory })
    }

    fn lock(&self) -> Result<File, InstallError> {
        let file =
            crate::safe_fs::open_lock_at(&self.directory, Path::new(".dependencies-cli.lock"))
                .map_err(io)?;
        file.lock_exclusive().map_err(io)?;
        Ok(file)
    }

    pub fn recover(&self) -> Result<(), InstallError> {
        let _lock = self.lock()?;
        self.recover_locked()
    }

    fn recover_locked(&self) -> Result<(), InstallError> {
        let Some(_) = file_digest(&self.directory, JOURNAL)? else {
            return Ok(());
        };
        let file =
            crate::safe_fs::open_regular_at(&self.directory, Path::new(JOURNAL)).map_err(io)?;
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
                    !matches!(suffix.len(), 6 | 24)
                        || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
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
        let stage = match self.directory.open_dir_nofollow(&journal.stage) {
            Ok(stage) => stage,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let receipt = file_digest(&self.directory, RECEIPT)?;
                let target = if present(&self.directory, &journal.target)? {
                    Some(tree(&self.directory, &journal.target)?)
                } else {
                    None
                };
                let committed = !journal.no_receipt
                    && receipt.as_deref() == Some(journal.new_receipt.as_str())
                    && target.as_deref() == Some(journal.new_tree.as_str());
                let rolled_back = receipt == journal.old_receipt && target == journal.old_tree;
                if committed || rolled_back {
                    self.directory.remove_file(JOURNAL).map_err(io)?;
                    return Ok(());
                }
                return Err(InstallError::Recovery(
                    "staging directory is missing and transaction outcome is ambiguous".into(),
                ));
            }
            Err(error) => {
                return Err(InstallError::Recovery(format!(
                    "staging directory is unsafe: {error}"
                )))
            }
        };
        let receipt_hash = file_digest(&self.directory, RECEIPT)?;
        let backup_receipt = if journal.receipt_transaction {
            file_digest(&stage, "old-receipt")?
        } else {
            None
        };
        let committed = if journal.no_receipt {
            if receipt_hash != journal.old_receipt {
                return Err(InstallError::Recovery(
                    "receipt changed while the transaction was in progress".into(),
                ));
            }
            match stage.symlink_metadata("committed") {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(io(error)),
                Ok(metadata) if metadata.file_type().is_file() && metadata.len() == 64 => {
                    let mut marker = String::new();
                    crate::safe_fs::open_regular_at(&stage, Path::new("committed"))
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
            validate_stage_cleanup(&stage, &journal)?;
            if tree(&self.directory, &journal.target)? != journal.new_tree {
                return Err(InstallError::Recovery(
                    "receipt committed but component has changed; backup preserved".into(),
                ));
            }
            let old_present = present(&stage, "old")?;
            if old_present && Some(tree(&stage, "old")?) != journal.old_tree {
                return Err(InstallError::Recovery(
                    "backup changed; refusing to remove it".into(),
                ));
            }
            if backup_receipt.is_some() && backup_receipt != journal.old_receipt {
                return Err(InstallError::Recovery(
                    "receipt backup changed; refusing to remove it".into(),
                ));
            }
            if old_present {
                stage
                    .open_dir_nofollow("old")
                    .map_err(io)?
                    .remove_open_dir_all()
                    .map_err(io)?;
            }
            if backup_receipt.is_some() {
                stage.remove_file("old-receipt").map_err(io)?;
            }
            stage.remove_open_dir_all().map_err(io)?;
            self.directory.remove_file(JOURNAL).map_err(io)?;
            return Ok(());
        }
        if journal.receipt_transaction && backup_receipt.is_some() {
            if backup_receipt != journal.old_receipt || receipt_hash.is_some() {
                return Err(InstallError::Recovery(
                    "receipt or its backup changed during the transaction".into(),
                ));
            }
            crate::safe_fs::rename_noreplace(&stage, "old-receipt", &self.directory, RECEIPT)
                .map_err(io)?;
        } else if receipt_hash != journal.old_receipt {
            return Err(InstallError::Recovery(
                "receipt changed while the transaction was in progress".into(),
            ));
        }
        if present(&stage, "old")? {
            if Some(tree(&stage, "old")?) != journal.old_tree {
                return Err(InstallError::Recovery(
                    "backup changed; refusing to restore it".into(),
                ));
            }
            if present(&self.directory, &journal.target)? {
                if tree(&self.directory, &journal.target)? != journal.new_tree
                    || present(&stage, "new")?
                {
                    return Err(InstallError::Recovery(
                        "installed target changed; backup preserved".into(),
                    ));
                }
                crate::safe_fs::rename_noreplace(&self.directory, &journal.target, &stage, "new")
                    .map_err(io)?;
            }
            crate::safe_fs::rename_noreplace(&stage, "old", &self.directory, &journal.target)
                .map_err(io)?;
        } else if journal.old_tree.is_some() {
            if Some(tree(&self.directory, &journal.target)?) != journal.old_tree
                || !present(&stage, "new")?
            {
                return Err(InstallError::Recovery(
                    "original target cannot be located safely".into(),
                ));
            }
        } else if present(&self.directory, &journal.target)? {
            if tree(&self.directory, &journal.target)? != journal.new_tree
                || present(&stage, "new")?
            {
                return Err(InstallError::Recovery(
                    "new target changed; refusing to remove it".into(),
                ));
            }
            crate::safe_fs::rename_noreplace(&self.directory, &journal.target, &stage, "new")
                .map_err(io)?;
        }
        validate_stage_cleanup(&stage, &journal)?;
        stage.remove_open_dir_all().map_err(io)?;
        self.directory.remove_file(JOURNAL).map_err(io)?;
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
        let old_receipt = file_digest(&self.directory, RECEIPT)?;
        if old_receipt.is_some() {
            receipt = Receipt::load_at(&self.directory, RECEIPT)
                .map_err(|error| InstallError::Invalid(error.to_string()))?;
        }
        if receipt.components.iter().any(|(other, entry)| {
            other != name && entry.installedPath.eq_ignore_ascii_case(target_name)
        }) {
            return Err(InstallError::Conflict(
                "another managed component owns this target".into(),
            ));
        }
        let old_tree = match self.directory.symlink_metadata(target_name) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(io(error)),
            Ok(metadata) if !metadata.file_type().is_dir() => {
                return Err(InstallError::Conflict(
                    "target is not a regular directory".into(),
                ))
            }
            Ok(_) => {
                let digest = tree(&self.directory, target_name)?;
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
        let (stage_name, stage) =
            crate::safe_fs::create_random_directory(&self.directory, STAGE_PREFIX).map_err(io)?;
        let preparation = (|| {
            stage.create_dir("extract").map_err(io)?;
            let extract = stage.open_dir_nofollow("extract").map_err(io)?;
            let nested = safe_extract_bytes(archive, &extract)
                .map_err(|error| InstallError::Invalid(error.to_string()))?;
            let root = match &nested {
                Some(name) => extract.open_dir_nofollow(name).map_err(io)?,
                None => extract.try_clone().map_err(io)?,
            };
            let new_tree = tree_sha256_dir(&root).map_err(InstallError::Invalid)?;
            drop(root);
            match nested {
                Some(name) => {
                    crate::safe_fs::rename_noreplace(&extract, &name, &stage, "new").map_err(io)?;
                    drop(extract);
                    stage.remove_dir("extract").map_err(io)?;
                }
                None => {
                    drop(extract);
                    crate::safe_fs::rename_noreplace(&stage, "extract", &stage, "new")
                        .map_err(io)?;
                }
            }
            component.installedPath = target_name.into();
            component.installedTreeSha256 = new_tree.clone();
            receipt.components.insert(name.into(), component);
            receipt
                .validate()
                .map_err(|error| InstallError::Invalid(error.to_string()))?;
            let receipt_bytes = serde_json::to_vec_pretty(&receipt)
                .map_err(|error| InstallError::Invalid(error.to_string()))?;
            if receipt_bytes.len() > 16 * 1024 * 1024 {
                return Err(InstallError::Invalid("receipt exceeds size limit".into()));
            }
            if write_receipt {
                write_new(&stage, "receipt.new", &receipt_bytes)?;
            }
            Ok((new_tree, sha256(&receipt_bytes)))
        })();
        let (new_tree, new_receipt) = match preparation {
            Ok(prepared) => prepared,
            Err(error) => {
                stage.remove_open_dir_all().map_err(io)?;
                return Err(error);
            }
        };
        let journal = Journal {
            schema_version: 1,
            stage: stage_name,
            target: target_name.into(),
            old_tree,
            new_tree,
            old_receipt,
            new_receipt,
            no_receipt: !write_receipt,
            receipt_transaction: write_receipt,
        };
        let journal_bytes =
            serde_json::to_vec(&journal).map_err(|error| InstallError::Io(error.to_string()))?;
        if let Err(error) = publish_file(&self.directory, JOURNAL, &journal_bytes) {
            if !present(&self.directory, JOURNAL)? {
                stage.remove_open_dir_all().map_err(io)?;
            }
            return Err(error);
        }
        let operation = (|| {
            if file_digest(&self.directory, RECEIPT)? != journal.old_receipt {
                return Err(InstallError::Conflict(
                    "receipt changed during installation".into(),
                ));
            }
            if journal.old_tree.is_some() {
                crate::safe_fs::rename_noreplace(&self.directory, target_name, &stage, "old")
                    .map_err(io)?;
                if Some(tree(&stage, "old")?) != journal.old_tree {
                    return Err(InstallError::Conflict(
                        "target changed during installation".into(),
                    ));
                }
            }
            crate::safe_fs::rename_noreplace(&stage, "new", &self.directory, target_name)
                .map_err(io)?;
            if tree(&self.directory, target_name)? != journal.new_tree {
                return Err(InstallError::Conflict(
                    "staged component changed during installation".into(),
                ));
            }
            if file_digest(&self.directory, RECEIPT)? != journal.old_receipt {
                return Err(InstallError::Conflict(
                    "receipt changed during installation".into(),
                ));
            }
            if write_receipt {
                if file_digest(&stage, "receipt.new")?.as_deref()
                    != Some(journal.new_receipt.as_str())
                {
                    return Err(InstallError::Conflict(
                        "staged receipt changed during installation".into(),
                    ));
                }
                if journal.old_receipt.is_some() {
                    crate::safe_fs::rename_noreplace(
                        &self.directory,
                        RECEIPT,
                        &stage,
                        "old-receipt",
                    )
                    .map_err(io)?;
                    if file_digest(&stage, "old-receipt")? != journal.old_receipt {
                        return Err(InstallError::Conflict(
                            "receipt changed during installation".into(),
                        ));
                    }
                }
                crate::safe_fs::rename_noreplace(&stage, "receipt.new", &self.directory, RECEIPT)
                    .map_err(io)?;
            } else {
                publish_file(&stage, "committed", journal.new_tree.as_bytes())?;
            }
            Ok(())
        })();
        drop(stage);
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
    use std::fs;

    fn tree(path: &Path) -> Result<String, InstallError> {
        crate::receipt::tree_sha256(path).map_err(InstallError::Invalid)
    }

    fn rename_noreplace(source: &Path, target: &Path) -> std::io::Result<()> {
        let source_dir = crate::safe_fs::open_directory(source.parent().unwrap())?;
        let target_dir = crate::safe_fs::open_directory(target.parent().unwrap())?;
        crate::safe_fs::rename_noreplace(
            &source_dir,
            source.file_name().unwrap().to_str().unwrap(),
            &target_dir,
            target.file_name().unwrap().to_str().unwrap(),
        )
    }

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

    #[cfg(unix)]
    #[test]
    fn installation_stays_anchored_when_components_path_is_replaced() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("components");
        let moved = temp.path().join("moved");
        let decoy = temp.path().join("decoy");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&decoy).unwrap();
        fs::write(decoy.join("sentinel"), b"keep").unwrap();
        let installer = Installer::new(&root).unwrap();
        let initial = archive(b"old");
        installer
            .install(
                "c",
                "c.4dbase",
                &initial,
                receipt(),
                component(&initial),
                false,
            )
            .unwrap();
        fs::rename(&root, &moved).unwrap();
        symlink(&decoy, &root).unwrap();
        let data = archive(b"new");
        installer
            .install("c", "c.4dbase", &data, receipt(), component(&data), false)
            .unwrap();
        assert_eq!(fs::read(moved.join("c.4dbase/data")).unwrap(), b"new");
        assert_eq!(fs::read(decoy.join("sentinel")).unwrap(), b"keep");
        assert!(!decoy.join("c.4dbase").exists());
        assert!(!decoy.join(RECEIPT).exists());
    }

    #[test]
    fn recovery_restores_component_and_receipt_after_receipt_backup() {
        let temp = tempfile::tempdir().unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let target = temp.path().join("c.4dbase");
        let stage = temp.path().join(format!("{STAGE_PREFIX}test00"));
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("old")).unwrap();
        fs::write(stage.join("old/data"), b"old").unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("data"), b"new").unwrap();
        fs::write(stage.join("old-receipt"), b"old receipt").unwrap();
        fs::write(stage.join("receipt.new"), b"new receipt").unwrap();
        let journal = Journal {
            schema_version: 1,
            stage: stage.file_name().unwrap().to_str().unwrap().into(),
            target: "c.4dbase".into(),
            old_tree: Some(tree(&stage.join("old")).unwrap()),
            new_tree: tree(&target).unwrap(),
            old_receipt: Some(sha256(b"old receipt")),
            new_receipt: sha256(b"new receipt"),
            no_receipt: false,
            receipt_transaction: true,
        };
        fs::write(
            temp.path().join(JOURNAL),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        installer.recover().unwrap();
        assert_eq!(fs::read(target.join("data")).unwrap(), b"old");
        assert_eq!(fs::read(temp.path().join(RECEIPT)).unwrap(), b"old receipt");
        assert!(!stage.exists());
    }

    #[cfg(unix)]
    #[test]
    fn recovery_stays_anchored_when_components_path_is_replaced() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("components");
        let moved = temp.path().join("moved");
        let decoy = temp.path().join("decoy");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&decoy).unwrap();
        fs::write(decoy.join("sentinel"), b"keep").unwrap();
        let stage = root.join(format!("{STAGE_PREFIX}test00"));
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("old")).unwrap();
        fs::write(stage.join("old/data"), b"old").unwrap();
        fs::create_dir(root.join("c.4dbase")).unwrap();
        fs::write(root.join("c.4dbase/data"), b"new").unwrap();
        let journal = Journal {
            schema_version: 1,
            stage: stage.file_name().unwrap().to_str().unwrap().into(),
            target: "c.4dbase".into(),
            old_tree: Some(tree(&stage.join("old")).unwrap()),
            new_tree: tree(&root.join("c.4dbase")).unwrap(),
            old_receipt: None,
            new_receipt: "1".repeat(64),
            no_receipt: false,
            receipt_transaction: false,
        };
        fs::write(root.join(JOURNAL), serde_json::to_vec(&journal).unwrap()).unwrap();
        let installer = Installer::new(&root).unwrap();
        fs::rename(&root, &moved).unwrap();
        symlink(&decoy, &root).unwrap();
        installer.recover().unwrap();
        assert_eq!(fs::read(moved.join("c.4dbase/data")).unwrap(), b"old");
        assert_eq!(fs::read(decoy.join("sentinel")).unwrap(), b"keep");
        assert!(!decoy.join("c.4dbase").exists());
    }

    #[test]
    fn recovery_preserves_component_backup_if_receipt_backup_was_changed() {
        let temp = tempfile::tempdir().unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let target = temp.path().join("c.4dbase");
        let stage = temp.path().join(format!("{STAGE_PREFIX}test00"));
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("old")).unwrap();
        fs::write(stage.join("old/data"), b"old").unwrap();
        fs::write(stage.join("old-receipt"), b"modified backup").unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("data"), b"new").unwrap();
        fs::write(temp.path().join(RECEIPT), b"new receipt").unwrap();
        let journal = Journal {
            schema_version: 1,
            stage: stage.file_name().unwrap().to_str().unwrap().into(),
            target: "c.4dbase".into(),
            old_tree: Some(tree(&stage.join("old")).unwrap()),
            new_tree: tree(&target).unwrap(),
            old_receipt: Some(sha256(b"old receipt")),
            new_receipt: sha256(b"new receipt"),
            no_receipt: false,
            receipt_transaction: true,
        };
        fs::write(
            temp.path().join(JOURNAL),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        assert!(installer.recover().is_err());
        assert_eq!(fs::read(stage.join("old/data")).unwrap(), b"old");
        assert_eq!(
            fs::read(stage.join("old-receipt")).unwrap(),
            b"modified backup"
        );
    }

    #[test]
    fn recovery_preserves_unrecognized_staging_files_and_backup() {
        let temp = tempfile::tempdir().unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let target = temp.path().join("c.4dbase");
        let stage = temp.path().join(format!("{STAGE_PREFIX}test00"));
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("old")).unwrap();
        fs::write(stage.join("old/data"), b"old").unwrap();
        fs::write(stage.join("unrelated-user-file"), b"keep").unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("data"), b"new").unwrap();
        fs::write(temp.path().join(RECEIPT), b"new receipt").unwrap();
        let journal = Journal {
            schema_version: 1,
            stage: stage.file_name().unwrap().to_str().unwrap().into(),
            target: "c.4dbase".into(),
            old_tree: Some(tree(&stage.join("old")).unwrap()),
            new_tree: tree(&target).unwrap(),
            old_receipt: None,
            new_receipt: sha256(b"new receipt"),
            no_receipt: false,
            receipt_transaction: true,
        };
        fs::write(
            temp.path().join(JOURNAL),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        assert!(installer.recover().is_err());
        assert_eq!(
            fs::read(stage.join("unrelated-user-file")).unwrap(),
            b"keep"
        );
        assert_eq!(fs::read(stage.join("old/data")).unwrap(), b"old");
        assert!(temp.path().join(JOURNAL).exists());
    }

    #[test]
    fn recovery_preserves_both_receipts_if_external_writer_replaces_receipt() {
        let temp = tempfile::tempdir().unwrap();
        let installer = Installer::new(temp.path()).unwrap();
        let target = temp.path().join("c.4dbase");
        let stage = temp.path().join(format!("{STAGE_PREFIX}test00"));
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("old")).unwrap();
        fs::write(stage.join("old/data"), b"old").unwrap();
        fs::write(stage.join("old-receipt"), b"old receipt").unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("data"), b"new").unwrap();
        fs::write(temp.path().join(RECEIPT), b"external receipt").unwrap();
        let journal = Journal {
            schema_version: 1,
            stage: stage.file_name().unwrap().to_str().unwrap().into(),
            target: "c.4dbase".into(),
            old_tree: Some(tree(&stage.join("old")).unwrap()),
            new_tree: tree(&target).unwrap(),
            old_receipt: Some(sha256(b"old receipt")),
            new_receipt: sha256(b"new receipt"),
            no_receipt: false,
            receipt_transaction: true,
        };
        fs::write(
            temp.path().join(JOURNAL),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        assert!(installer.recover().is_err());
        assert_eq!(fs::read(stage.join("old-receipt")).unwrap(), b"old receipt");
        assert_eq!(
            fs::read(temp.path().join(RECEIPT)).unwrap(),
            b"external receipt"
        );
        assert_eq!(fs::read(stage.join("old/data")).unwrap(), b"old");
    }

    #[test]
    fn recovery_finishes_if_stage_was_removed_before_journal() {
        for committed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let installer = Installer::new(temp.path()).unwrap();
            let target = temp.path().join("c.4dbase");
            fs::create_dir(&target).unwrap();
            fs::write(target.join("data"), if committed { b"new" } else { b"old" }).unwrap();
            let actual = tree(&target).unwrap();
            let journal = Journal {
                schema_version: 1,
                stage: format!("{STAGE_PREFIX}test00"),
                target: "c.4dbase".into(),
                old_tree: Some(if committed {
                    "a".repeat(64)
                } else {
                    actual.clone()
                }),
                new_tree: if committed { actual } else { "b".repeat(64) },
                old_receipt: Some(sha256(b"old receipt")),
                new_receipt: sha256(b"new receipt"),
                no_receipt: false,
                receipt_transaction: true,
            };
            fs::write(
                temp.path().join(RECEIPT),
                if committed {
                    b"new receipt"
                } else {
                    b"old receipt"
                },
            )
            .unwrap();
            fs::write(
                temp.path().join(JOURNAL),
                serde_json::to_vec(&journal).unwrap(),
            )
            .unwrap();
            installer.recover().unwrap();
            assert!(!temp.path().join(JOURNAL).exists());
        }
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
            receipt_transaction: false,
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
            receipt_transaction: false,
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
            receipt_transaction: false,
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
            receipt_transaction: false,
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
                receipt_transaction: false,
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
