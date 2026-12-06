use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
#[cfg(test)]
use std::fs;
use std::io::Read;
use std::path::Path;
use thiserror::Error;

const MAX_RECEIPT: u64 = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize, Clone)]
#[allow(non_snake_case)]
pub struct Receipt {
    pub schemaVersion: u32,
    pub toolVersion: String,
    pub package: Value,
    pub runtime: Value,
    pub components: BTreeMap<String, ReceiptComponent>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[allow(non_snake_case)]
pub struct ReceiptComponent {
    pub provider: String,
    pub repository: String,
    #[serde(default)]
    pub host: Option<String>,
    pub tag: String,
    #[serde(default)]
    pub declaration: Option<Value>,
    #[serde(default)]
    pub dependencies: Option<Value>,
    pub archiveSha256: String,
    pub archiveSize: u64,
    pub installedPath: String,
    pub installedTreeSha256: String,
    pub primary: bool,
    pub installedBy: String,
}

#[derive(Debug, Error)]
pub enum ReceiptError {
    #[error("receipt is unreadable or malformed: {0}")]
    Invalid(String),
    #[error("unsupported receipt schema")]
    Unsupported,
    #[error("filesystem error: {0}")]
    Io(String),
}

impl Receipt {
    pub fn load(path: &Path) -> Result<Self, ReceiptError> {
        let file =
            crate::safe_fs::open_regular(path).map_err(|e| ReceiptError::Invalid(e.to_string()))?;
        let size = file
            .metadata()
            .map_err(|e| ReceiptError::Invalid(e.to_string()))?
            .len();
        Self::read_from(file, size)
    }

    pub(crate) fn load_at(directory: &cap_std::fs::Dir, name: &str) -> Result<Self, ReceiptError> {
        let file = crate::safe_fs::open_regular_at(directory, Path::new(name))
            .map_err(|error| ReceiptError::Invalid(error.to_string()))?;
        let size = file
            .metadata()
            .map_err(|error| ReceiptError::Invalid(error.to_string()))?
            .len();
        Self::read_from(file, size)
    }

    fn read_from(file: impl Read, size: u64) -> Result<Self, ReceiptError> {
        if size > MAX_RECEIPT {
            return Err(ReceiptError::Invalid("receipt exceeds size limit".into()));
        }
        let mut text = String::new();
        file.take(MAX_RECEIPT + 1)
            .read_to_string(&mut text)
            .map_err(|e| ReceiptError::Invalid(e.to_string()))?;
        if text.len() as u64 > MAX_RECEIPT {
            return Err(ReceiptError::Invalid("receipt exceeds size limit".into()));
        }
        let receipt: Receipt =
            serde_json::from_str(&text).map_err(|e| ReceiptError::Invalid(e.to_string()))?;
        if receipt.schemaVersion != 1 {
            return Err(ReceiptError::Unsupported);
        }
        receipt.validate()?;
        Ok(receipt)
    }

    pub fn validate(&self) -> Result<(), ReceiptError> {
        if self.schemaVersion != 1 {
            return Err(ReceiptError::Unsupported);
        }
        let mut paths = HashSet::new();
        for component in self.components.values() {
            if !safe_component_name(&component.installedPath)
                || component.installedBy != "dependencies-cli"
                || !valid_sha256(&component.installedTreeSha256)
                || !valid_sha256(&component.archiveSha256)
                || !paths.insert(component.installedPath.to_lowercase())
                || component
                    .dependencies
                    .as_ref()
                    .is_some_and(|value| !value.is_object())
            {
                return Err(ReceiptError::Invalid(
                    "invalid component ownership, path, or digest".into(),
                ));
            }
        }
        Ok(())
    }
    pub fn write_atomic(path: &Path, receipt: &Receipt) -> Result<(), ReceiptError> {
        receipt.validate()?;
        let data =
            serde_json::to_vec_pretty(receipt).map_err(|e| ReceiptError::Invalid(e.to_string()))?;
        if data.len() as u64 > MAX_RECEIPT {
            return Err(ReceiptError::Invalid("receipt exceeds size limit".into()));
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| ReceiptError::Invalid("receipt has no file name".into()))?;
        let parent = match std::fs::canonicalize(parent) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => parent.to_path_buf(),
            Err(error) => return Err(ReceiptError::Io(error.to_string())),
        };
        let directory = crate::safe_fs::open_or_create_directory(&parent)
            .map_err(|error| ReceiptError::Io(error.to_string()))?;
        crate::safe_fs::write_atomic_at(&directory, name, &data)
            .map_err(|error| ReceiptError::Io(error.to_string()))?;
        Ok(())
    }
    pub fn verify(&self, components: &Path) -> Vec<String> {
        use cap_fs_ext::DirExt;
        let mut failures = Vec::new();
        let directory = match crate::safe_fs::open_directory(components) {
            Ok(directory) => directory,
            Err(error) => {
                failures.push(format!(
                    "Components directory is missing or unsafe: {error}"
                ));
                return failures;
            }
        };
        for (name, component) in &self.components {
            if !safe_component_name(&component.installedPath)
                || component.installedBy != "dependencies-cli"
            {
                failures.push(format!(
                    "{name}: invalid managed component path or ownership"
                ));
                continue;
            }
            let child = match directory.open_dir_nofollow(&component.installedPath) {
                Ok(child) => child,
                Err(error) => {
                    failures.push(format!(
                        "{name}: missing or unsafe managed component: {error}"
                    ));
                    continue;
                }
            };
            match tree_sha256_dir(&child) {
                Ok(actual) if actual == component.installedTreeSha256 => {}
                Ok(_) => failures.push(format!("{name}: managed component content changed")),
                Err(error) => failures.push(format!("{name}: cannot verify component: {error}")),
            }
        }
        failures
    }
}

pub fn safe_component_name(name: &str) -> bool {
    crate::archive::portable_path_component(name)
        && !name.to_ascii_lowercase().starts_with(".dependencies-cli")
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn tree_sha256(root: &Path) -> Result<String, String> {
    let dir = crate::safe_fs::open_directory(root).map_err(|e| e.to_string())?;
    tree_sha256_dir(&dir)
}

pub(crate) fn tree_sha256_dir(root: &cap_std::fs::Dir) -> Result<String, String> {
    use cap_fs_ext::DirExt;
    fn walk(dir: &cap_std::fs::Dir, relative: &Path, out: &mut Sha256) -> Result<(), String> {
        let mut entries: Vec<_> = dir
            .entries()
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let entry_relative = relative.join(&name);
            let rel = entry_relative
                .to_str()
                .ok_or("component path is not UTF-8")?
                .replace('\\', "/");
            let file_type = entry.file_type().map_err(|e| e.to_string())?;
            out.update((rel.len() as u64).to_be_bytes());
            out.update(rel.as_bytes());
            if file_type.is_dir() {
                out.update(b"D");
                let child = dir.open_dir_nofollow(&name).map_err(|e| e.to_string())?;
                walk(&child, &entry_relative, out)?;
            } else if file_type.is_file() {
                out.update(b"F");
                let mut file = crate::safe_fs::open_regular_at(dir, Path::new(&name))
                    .map_err(|e| e.to_string())?;
                let metadata = file.metadata().map_err(|e| e.to_string())?;
                out.update(metadata.len().to_be_bytes());
                let mut buffer = [0; 65536];
                loop {
                    let count = file.read(&mut buffer).map_err(|e| e.to_string())?;
                    if count == 0 {
                        break;
                    }
                    out.update(&buffer[..count]);
                }
            } else {
                return Err(format!("unsupported component file type: {rel}"));
            }
        }
        Ok(())
    }
    let mut hasher = Sha256::new();
    walk(root, Path::new(""), &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_receipt() -> Receipt {
        Receipt {
            schemaVersion: 1,
            toolVersion: "0.1.0".to_string(),
            package: json!({"manifestPath":"Project/Sources/dependencies.json"}),
            runtime: json!({"name":"tool4d","version":"21R5"}),
            components: BTreeMap::new(),
        }
    }

    #[test]
    fn writes_and_loads_receipt_atomically() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".dependencies-cli.json");
        let receipt = sample_receipt();
        Receipt::write_atomic(&path, &receipt).unwrap();
        let loaded = Receipt::load(&path).unwrap();
        assert_eq!(loaded.schemaVersion, 1);
    }

    fn component(path: &str, digest: &str) -> ReceiptComponent {
        ReceiptComponent {
            provider: "github".into(),
            repository: "o/r".into(),
            host: None,
            tag: "v1".into(),
            declaration: None,
            dependencies: None,
            archiveSha256: "a".repeat(64),
            archiveSize: 1,
            installedPath: path.into(),
            installedTreeSha256: digest.into(),
            primary: true,
            installedBy: "dependencies-cli".into(),
        }
    }

    #[test]
    fn verify_detects_modified_or_missing_content() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("component");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("data"), b"one").unwrap();
        let digest = tree_sha256(&root).unwrap();
        let mut receipt = sample_receipt();
        receipt
            .components
            .insert("name".into(), component("component", &digest));
        assert!(receipt.verify(temp.path()).is_empty());
        fs::write(root.join("data"), b"two").unwrap();
        assert_eq!(receipt.verify(temp.path()).len(), 1);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(receipt.verify(temp.path()).len(), 1);
    }

    #[test]
    fn receipt_refuses_paths_outside_components() {
        let temp = tempfile::tempdir().unwrap();
        for path in [
            "../secret",
            "/tmp/secret",
            "a\\b",
            "C:secret",
            "CON.4dbase",
            ".",
        ] {
            let mut receipt = sample_receipt();
            receipt
                .components
                .insert("name".into(), component(path, &"b".repeat(64)));
            let file = temp.path().join("receipt.json");
            fs::write(&file, serde_json::to_vec(&receipt).unwrap()).unwrap();
            assert!(Receipt::load(&file).is_err(), "{path}");
            assert!(!receipt.verify(temp.path()).is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn verification_rejects_symlinked_roots_and_entries() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let component = temp.path().join("component");
        fs::create_dir(&component).unwrap();
        symlink(temp.path(), component.join("link")).unwrap();
        assert!(tree_sha256(&component).is_err());
        symlink(&component, temp.path().join("root-link")).unwrap();
        assert!(tree_sha256(&temp.path().join("root-link")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn receipt_loader_rejects_symlink() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let receipt = temp.path().join("receipt");
        Receipt::write_atomic(&receipt, &sample_receipt()).unwrap();
        let link = temp.path().join("link");
        symlink(&receipt, &link).unwrap();
        assert!(Receipt::load(&link).is_err());
        assert!(Receipt::load(&receipt).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn tree_hash_remains_anchored_when_root_path_is_replaced() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let moved = temp.path().join("moved");
        let decoy = temp.path().join("decoy");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&decoy).unwrap();
        fs::write(original.join("data"), b"original").unwrap();
        fs::write(decoy.join("data"), b"decoy").unwrap();
        let expected = tree_sha256(&original).unwrap();
        let anchored = crate::safe_fs::open_directory(&original).unwrap();
        fs::rename(&original, &moved).unwrap();
        symlink(&decoy, &original).unwrap();
        assert_eq!(tree_sha256_dir(&anchored).unwrap(), expected);
        assert_ne!(tree_sha256(&decoy).unwrap(), expected);
    }
}
