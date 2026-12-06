use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self};
use std::io::Write;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Serialize, Deserialize)]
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
    pub tag: String,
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
        let text = fs::read_to_string(path).map_err(|e| ReceiptError::Invalid(e.to_string()))?;
        let receipt: Receipt =
            serde_json::from_str(&text).map_err(|e| ReceiptError::Invalid(e.to_string()))?;
        if receipt.schemaVersion != 1 {
            return Err(ReceiptError::Unsupported);
        }
        Ok(receipt)
    }
    pub fn write_atomic(path: &Path, receipt: &Receipt) -> Result<(), ReceiptError> {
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
        for (name, component) in &self.components {
            let path = components.join(&component.installedPath);
            if !path.is_dir() {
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

pub fn tree_sha256(root: &Path) -> Result<String, String> {
    fn walk(root: &Path, path: &Path, out: &mut Sha256) -> Result<(), String> {
        let mut entries: Vec<_> = fs::read_dir(path)
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let entry_path = entry.path();
            let rel = entry_path.strip_prefix(root).map_err(|e| e.to_string())?;
            if entry_path.is_dir() {
                out.update(rel.to_string_lossy().as_bytes());
                out.update(b"\0");
                walk(root, &entry_path, out)?;
            } else {
                out.update(rel.to_string_lossy().as_bytes());
                out.update(b"\0");
                let bytes = fs::read(&entry_path).map_err(|e| e.to_string())?;
                out.update(&bytes);
            }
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
}
