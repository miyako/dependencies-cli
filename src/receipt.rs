use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use thiserror::Error;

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
        let metadata =
            fs::symlink_metadata(path).map_err(|e| ReceiptError::Invalid(e.to_string()))?;
        if !metadata.file_type().is_file() {
            return Err(ReceiptError::Invalid(
                "receipt must be a regular file".into(),
            ));
        }
        let text = fs::read_to_string(path).map_err(|e| ReceiptError::Invalid(e.to_string()))?;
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
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| ReceiptError::Io(e.to_string()))?;
        }
        let data =
            serde_json::to_vec_pretty(receipt).map_err(|e| ReceiptError::Invalid(e.to_string()))?;
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| Path::new(".")))
                .map_err(|e| ReceiptError::Io(e.to_string()))?;
        temp.write_all(&data)
            .map_err(|e| ReceiptError::Io(e.to_string()))?;
        temp.as_file_mut()
            .sync_all()
            .map_err(|e| ReceiptError::Io(e.to_string()))?;
        temp.persist(path)
            .map_err(|e| ReceiptError::Io(e.error.to_string()))?;
        Ok(())
    }
    pub fn verify(&self, components: &Path) -> Vec<String> {
        let mut failures = Vec::new();
        if !fs::symlink_metadata(components).is_ok_and(|metadata| metadata.file_type().is_dir()) {
            failures.push("Components directory is missing or is a symlink".into());
            return failures;
        }
        for (name, component) in &self.components {
            if !safe_component_name(&component.installedPath)
                || component.installedBy != "dependencies-cli"
            {
                failures.push(format!(
                    "{name}: invalid managed component path or ownership"
                ));
                continue;
            }
            let path = components.join(&component.installedPath);
            if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_dir()) {
                failures.push(format!(
                    "{name}: missing managed component {path}",
                    path = path.display()
                ));
                continue;
            }
            match tree_sha256(&path) {
                Ok(actual) if actual == component.installedTreeSha256 => {}
                Ok(_) => failures.push(format!("{name}: managed component content changed")),
                Err(error) => failures.push(format!("{name}: cannot verify component: {error}")),
            }
        }
        failures
    }
}

pub fn safe_component_name(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| c.is_control())
        || name.to_ascii_lowercase().starts_with(".dependencies-cli")
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    !(matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem.strip_prefix("COM").is_some_and(|suffix| {
            matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        })
        || stem.strip_prefix("LPT").is_some_and(|suffix| {
            matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        }))
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn tree_sha256(root: &Path) -> Result<String, String> {
    fn walk(root: &Path, path: &Path, out: &mut Sha256) -> Result<(), String> {
        let mut entries: Vec<_> = fs::read_dir(path)
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let entry_path = entry.path();
            let rel = entry_path.strip_prefix(root).map_err(|e| e.to_string())?;
            let rel = rel
                .to_str()
                .ok_or("component path is not UTF-8")?
                .replace('\\', "/");
            let metadata = fs::symlink_metadata(&entry_path).map_err(|e| e.to_string())?;
            let file_type = metadata.file_type();
            out.update((rel.len() as u64).to_be_bytes());
            out.update(rel.as_bytes());
            if file_type.is_dir() {
                out.update(b"D");
                walk(root, &entry_path, out)?;
            } else if file_type.is_file() {
                out.update(b"F");
                out.update(metadata.len().to_be_bytes());
                let mut file = File::open(&entry_path).map_err(|e| e.to_string())?;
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
        let metadata = fs::symlink_metadata(root).map_err(|e| e.to_string())?;
        if !metadata.file_type().is_dir() {
            return Err("component root must be a directory, not a symlink".into());
        }
        Ok(())
    }
    let mut hasher = Sha256::new();
    walk(root, root, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

pub fn clean_cache(cache: &Path, dry_run: bool, yes: bool) -> Result<Value, ReceiptError> {
    if !cache.exists() {
        return Ok(
            json!({"schemaVersion":1,"command":"clean-cache","removed":[],"dryRun":dry_run}),
        );
    }
    if !dry_run && !yes {
        return Err(ReceiptError::Invalid(
            "destructive cache cleanup requires --yes".to_string(),
        ));
    }
    let mut removed = Vec::new();
    for entry in fs::read_dir(cache)
        .map_err(|e| ReceiptError::Io(e.to_string()))?
        .flatten()
    {
        let path = entry.path();
        if !dry_run {
            if path.is_dir() {
                fs::remove_dir_all(&path).map_err(|e| ReceiptError::Io(e.to_string()))?;
            } else {
                fs::remove_file(&path).map_err(|e| ReceiptError::Io(e.to_string()))?;
            }
        }
        removed.push(path.display().to_string());
    }
    Ok(json!({"schemaVersion":1,"command":"clean-cache","removed":removed,"dryRun":dry_run}))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn clean_cache_dry_run_never_deletes() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("archive.zip"), b"x").unwrap();
        let report = clean_cache(temp.path(), true, false).unwrap();
        assert!(temp.path().join("archive.zip").is_file());
        assert_eq!(report["dryRun"], true);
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
}
