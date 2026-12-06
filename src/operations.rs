use crate::archive::{safe_extract, sha256, ArchiveError};
use crate::cache::{Cache, CacheError};
use crate::graph::{Entry, Graph, GraphError};
use crate::installer::{InstallError, Installer};
use crate::project::{Detail, ProjectSource};
use crate::receipt::{safe_component_name, tree_sha256, Receipt, ReceiptComponent};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

pub trait Downloader {
    fn download(&self, name: &str) -> Result<Vec<u8>, GraphError>;
    fn pin(&self, _name: &str) -> Option<&ReceiptComponent> {
        None
    }
}

impl Downloader for ProjectSource {
    fn download(&self, name: &str) -> Result<Vec<u8>, GraphError> {
        ProjectSource::download(self, name)
    }
    fn pin(&self, name: &str) -> Option<&ReceiptComponent> {
        ProjectSource::pin(self, name)
    }
}

#[derive(Debug)]
pub enum Outcome {
    Installed {
        path: PathBuf,
        archive_sha256: String,
        cache_warning: Option<String>,
    },
    Reused {
        path: PathBuf,
    },
    Unmanaged {
        path: PathBuf,
    },
    Failed {
        code: &'static str,
        reason: String,
        fatal: bool,
    },
}

pub fn target_name(name: &str) -> Result<String, GraphError> {
    if !safe_component_name(name) {
        return Err(GraphError::fatal("unsafe dependency name"));
    }
    let name = if name.to_ascii_lowercase().ends_with(".4dbase") {
        name.to_owned()
    } else {
        format!("{name}.4dbase")
    };
    if !safe_component_name(&name) {
        return Err(GraphError::fatal("unsafe component target name"));
    }
    Ok(name)
}

pub fn eligible_pins(
    receipt: &Receipt,
    components: &Path,
    cache: Option<&Cache>,
    offline: bool,
) -> Result<(HashMap<String, ReceiptComponent>, Vec<String>), GraphError> {
    let mut pins = HashMap::new();
    let mut warnings = Vec::new();
    for (name, component) in &receipt.components {
        if component.declaration.is_none()
            || !component
                .dependencies
                .as_ref()
                .is_some_and(Value::is_object)
        {
            warnings.push(format!(
                "{name}: receipt lacks declaration or dependency metadata; pin cannot be used"
            ));
            continue;
        }
        let path = components.join(&component.installedPath);
        let installed_valid = match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(GraphError::fatal(error.to_string())),
            Ok(metadata) if !metadata.file_type().is_dir() => {
                return Err(GraphError::fatal(format!(
                    "{name}: managed component is not a directory"
                )));
            }
            Ok(_) => {
                let digest = tree_sha256(&path).map_err(GraphError::fatal)?;
                if digest != component.installedTreeSha256 {
                    warnings.push(format!("{name}: installed component has changed"));
                    false
                } else {
                    true
                }
            }
        };
        let cached_valid = if installed_valid {
            false
        } else {
            match cache.map(|cache| cache.read_without_writes(&component.archiveSha256)) {
                Some(Ok(data)) if data.len() as u64 == component.archiveSize => true,
                Some(Ok(_)) | Some(Err(CacheError::Integrity)) if offline => {
                    return Err(GraphError::fatal(format!(
                        "{name}: cached archive failed verification"
                    ))
                    .with_code("archive_integrity_failure"))
                }
                Some(Ok(_)) | Some(Err(CacheError::Integrity)) => {
                    warnings.push(format!("{name}: cached archive failed verification"));
                    false
                }
                Some(Err(CacheError::Miss(_))) | None => false,
                Some(Err(error)) => return Err(GraphError::fatal(error.to_string())),
            }
        };
        if installed_valid || cached_valid {
            pins.insert(name.clone(), component.clone());
        } else {
            warnings.push(format!(
                "{name}: no verified installed tree or cached archive; pin cannot be used"
            ));
        }
    }
    Ok((pins, warnings))
}

pub fn existing_override(
    components: &Path,
    name: &str,
    target: &str,
) -> Result<Option<PathBuf>, GraphError> {
    let alternatives = [target.to_owned(), format!("{name}.4DZ"), name.to_owned()];
    for candidate in alternatives {
        if !safe_component_name(&candidate) {
            return Err(GraphError::fatal("unsafe component target name"));
        }
        let path = components.join(candidate);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(GraphError::fatal(format!(
                    "refusing symlinked component {}",
                    path.display()
                )))
            }
            Ok(_) => return Ok(Some(path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(GraphError::fatal(error.to_string())),
        }
    }
    Ok(None)
}

pub fn managed(
    receipt: Option<&Receipt>,
    entry: &Entry,
    path: &Path,
    target: &str,
) -> Result<bool, GraphError> {
    let Some(component) = receipt.and_then(|receipt| receipt.components.get(&entry.name)) else {
        return Ok(false);
    };
    if component.installedPath != target {
        return Ok(false);
    }
    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir()) {
        return Err(GraphError::fatal("managed component is not a directory"));
    }
    let actual = tree_sha256(path).map_err(GraphError::fatal)?;
    if actual != component.installedTreeSha256 {
        return Err("managed component has changed; use --force to replace it".into());
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub fn install_graph(
    graph: &Graph,
    details: &HashMap<String, Detail>,
    downloader: &dyn Downloader,
    components: &Path,
    cache: &Cache,
    runtime: &Value,
    force: bool,
    no_lock: bool,
) -> HashMap<String, Outcome> {
    let mut outcomes = HashMap::new();
    let mut installer: Option<Installer> = match fs::symlink_metadata(components) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Ok(metadata) if metadata.file_type().is_dir() => {
            match Installer::new(components).and_then(|installer| {
                installer.recover()?;
                Ok(installer)
            }) {
                Ok(installer) => Some(installer),
                Err(error) => {
                    for entry in &graph.entries {
                        if details
                            .get(&entry.name)
                            .is_some_and(|detail| detail.provider != "local")
                        {
                            outcomes.insert(
                                entry.name.clone(),
                                Outcome::Failed {
                                    code: "transaction_recovery_failed",
                                    reason: error.to_string(),
                                    fatal: true,
                                },
                            );
                        }
                    }
                    return outcomes;
                }
            }
        }
        result => {
            let reason = match result {
                Err(error) => error.to_string(),
                Ok(_) => "Components must be a directory, not a symlink".into(),
            };
            for entry in &graph.entries {
                if details
                    .get(&entry.name)
                    .is_some_and(|detail| detail.provider != "local")
                {
                    outcomes.insert(
                        entry.name.clone(),
                        Outcome::Failed {
                            code: "filesystem_error",
                            reason: reason.clone(),
                            fatal: true,
                        },
                    );
                }
            }
            return outcomes;
        }
    };
    for entry in &graph.entries {
        if entry.error.is_some() || entry.disabled {
            continue;
        }
        let Some(detail) = details.get(&entry.name) else {
            continue;
        };
        if detail.provider == "local" {
            continue;
        }
        let result = (|| -> Result<Outcome, GraphError> {
            let target = target_name(&entry.name)?;
            let receipt_path = components.join(".dependencies-cli.json");
            let existing_receipt = match fs::symlink_metadata(&receipt_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(GraphError::fatal(error.to_string())),
                Ok(_) => Some(
                    Receipt::load(&receipt_path)
                        .map_err(|error| GraphError::fatal(error.to_string()))?,
                ),
            };
            if let Some(path) = existing_override(components, &entry.name, &target)? {
                match managed(existing_receipt.as_ref(), entry, &path, &target) {
                    Ok(true) if downloader.pin(&entry.name).is_some() => {
                        return Ok(Outcome::Reused { path })
                    }
                    Ok(true) => {}
                    Ok(false) if !force => return Ok(Outcome::Unmanaged { path }),
                    Err(error) if error.fatal => return Err(error),
                    Err(error) if !force => return Err(error),
                    _ if path != components.join(&target) => {
                        return Err(
                            "cannot force-replace a non-directory Components override".into()
                        )
                    }
                    _ => {}
                }
            }
            let mut cache_warning = None;
            let data = match downloader.pin(&entry.name) {
                Some(pin) => match cache.read(&pin.archiveSha256) {
                    Ok(data) if data.len() as u64 == pin.archiveSize => data,
                    Ok(_) | Err(CacheError::Integrity) => {
                        cache_warning = Some(format!(
                            "{}: cached archive failed verification; downloading again",
                            entry.name
                        ));
                        downloader.download(&entry.name).map_err(|error| {
                            GraphError::fatal(format!(
                                "cached archive failed verification; {}",
                                error.message
                            ))
                            .with_code("archive_integrity_failure")
                        })?
                    }
                    Err(CacheError::Miss(_)) => {
                        cache_warning = Some(format!(
                            "{}: cached archive missing; downloading again",
                            entry.name
                        ));
                        downloader.download(&entry.name)?
                    }
                    Err(error) => return Err(GraphError::fatal(error.to_string())),
                },
                None => downloader.download(&entry.name)?,
            };
            let validation =
                tempfile::tempdir().map_err(|error| GraphError::fatal(error.to_string()))?;
            let archive_path = validation.path().join("archive.zip");
            fs::write(&archive_path, &data)
                .map_err(|error| GraphError::fatal(error.to_string()))?;
            safe_extract(&archive_path, &validation.path().join("extracted")).map_err(|error| {
                let code = match error {
                    ArchiveError::TooLarge => "archive_too_large",
                    ArchiveError::Unsafe(_) => "unsafe_archive",
                    ArchiveError::NotComponent | ArchiveError::Malformed(_) => "invalid_archive",
                    ArchiveError::Io(_) => "filesystem_error",
                };
                GraphError::fatal(error.to_string()).with_code(code)
            })?;
            let digest = cache
                .store(&data)
                .map_err(|error| GraphError::fatal(error.to_string()))?;
            if digest != sha256(&data) {
                return Err(GraphError::fatal("archive cache identity mismatch"));
            }
            let installer = match installer.as_ref() {
                Some(installer) => installer,
                None => {
                    installer = Some(
                        Installer::new(components)
                            .map_err(|error| GraphError::fatal(error.to_string()))?,
                    );
                    installer.as_ref().unwrap()
                }
            };
            let receipt = Receipt {
                schemaVersion: 1,
                toolVersion: env!("CARGO_PKG_VERSION").into(),
                package: json!({"manifestPath":"Project/Sources/dependencies.json"}),
                runtime: runtime.clone(),
                components: BTreeMap::new(),
            };
            let component = ReceiptComponent {
                provider: detail.provider.clone(),
                repository: detail
                    .repository
                    .clone()
                    .ok_or("missing repository identity")?,
                host: detail.host.clone(),
                tag: entry.node.tag.clone().ok_or("missing resolved tag")?,
                declaration: Some(entry.declaration.clone()),
                dependencies: Some(Value::Object(entry.node.children.clone())),
                archiveSha256: digest.clone(),
                archiveSize: data.len() as u64,
                installedPath: String::new(),
                installedTreeSha256: String::new(),
                primary: entry.primary,
                installedBy: "dependencies-cli".into(),
            };
            let result = if no_lock {
                installer.install_without_receipt(
                    &entry.name,
                    &target,
                    &data,
                    receipt,
                    component,
                    force,
                )
            } else {
                installer.install(&entry.name, &target, &data, receipt, component, force)
            };
            result.map_err(|error| match error {
                InstallError::Conflict(_) => {
                    GraphError::incomplete(error.to_string()).with_code("installation_conflict")
                }
                InstallError::Invalid(_) => {
                    GraphError::fatal(error.to_string()).with_code("invalid_input")
                }
                InstallError::Io(_) => {
                    GraphError::fatal(error.to_string()).with_code("filesystem_error")
                }
                InstallError::Recovery(_) => {
                    GraphError::fatal(error.to_string()).with_code("transaction_recovery_failed")
                }
            })?;
            Ok(Outcome::Installed {
                path: components.join(target),
                archive_sha256: digest,
                cache_warning,
            })
        })();
        outcomes.insert(
            entry.name.clone(),
            result.unwrap_or_else(|error| Outcome::Failed {
                code: error.code,
                reason: error.message,
                fatal: error.fatal,
            }),
        );
    }
    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Node;
    use serde_json::Map;
    use std::cell::RefCell;
    use std::io::Write;

    struct Fake {
        archive: Vec<u8>,
        calls: RefCell<Vec<String>>,
    }

    impl Downloader for Fake {
        fn download(&self, name: &str) -> Result<Vec<u8>, GraphError> {
            self.calls.borrow_mut().push(name.into());
            Ok(self.archive.clone())
        }
    }

    fn archive(content: &[u8]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut bytes);
            let options = zip::write::SimpleFileOptions::default();
            writer
                .start_file("c.4dbase/Project/c.4DProject", options)
                .unwrap();
            writer.write_all(b"{}").unwrap();
            writer.start_file("c.4dbase/data", options).unwrap();
            writer.write_all(content).unwrap();
            writer.finish().unwrap();
        }
        bytes.into_inner()
    }

    fn graph(names: &[&str]) -> (Graph, HashMap<String, Detail>) {
        let mut graph = Graph::default();
        let mut details = HashMap::new();
        for name in names {
            graph.entries.push(Entry {
                name: (*name).into(),
                declaration: json!({"github":"o/r","tag":"v1"}),
                primary: true,
                node: Node {
                    tag: Some("v1".into()),
                    children: Map::new(),
                },
                conflict: None,
                disabled: false,
                error: None,
            });
            details.insert(
                (*name).into(),
                Detail {
                    provider: "github".into(),
                    repository: Some("o/r".into()),
                    host: None,
                    path: None,
                    release: None,
                    pinned: false,
                },
            );
        }
        (graph, details)
    }

    #[test]
    fn installs_all_remote_entries_with_receipt_and_cache() {
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(&temp.path().join("cache")).unwrap();
        let components = temp.path().join("Components");
        let fake = Fake {
            archive: archive(b"component"),
            calls: RefCell::new(Vec::new()),
        };
        let (graph, details) = graph(&["first", "second"]);
        let outcomes = install_graph(
            &graph,
            &details,
            &fake,
            &components,
            &cache,
            &json!({}),
            false,
            false,
        );
        assert!(outcomes
            .values()
            .all(|outcome| matches!(outcome, Outcome::Installed { .. })));
        assert_eq!(fake.calls.borrow().len(), 2);
        let receipt = Receipt::load(&components.join(".dependencies-cli.json")).unwrap();
        assert_eq!(receipt.components.len(), 2);
        assert!(receipt.verify(&components).is_empty());
        assert!(cache
            .read(&receipt.components["first"].archiveSha256)
            .is_ok());
    }

    #[test]
    fn protects_unmanaged_component_without_downloading() {
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(&temp.path().join("cache")).unwrap();
        let components = temp.path().join("Components");
        fs::create_dir_all(components.join("first.4dbase")).unwrap();
        fs::write(components.join("first.4dbase/data"), b"manual").unwrap();
        let fake = Fake {
            archive: archive(b"new"),
            calls: RefCell::new(Vec::new()),
        };
        let (graph, details) = graph(&["first"]);
        let outcomes = install_graph(
            &graph,
            &details,
            &fake,
            &components,
            &cache,
            &json!({}),
            false,
            false,
        );
        assert!(matches!(outcomes["first"], Outcome::Unmanaged { .. }));
        assert!(fake.calls.borrow().is_empty());
        assert_eq!(
            fs::read(components.join("first.4dbase/data")).unwrap(),
            b"manual"
        );
        assert!(!components.join(".dependencies-cli.json").exists());
    }

    #[test]
    fn no_lock_install_does_not_create_or_change_receipt() {
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(&temp.path().join("cache")).unwrap();
        let components = temp.path().join("Components");
        let (graph, details) = graph(&["first"]);
        let first = Fake {
            archive: archive(b"first"),
            calls: RefCell::new(Vec::new()),
        };
        let outcomes = install_graph(
            &graph,
            &details,
            &first,
            &components,
            &cache,
            &json!({}),
            false,
            true,
        );
        assert!(matches!(outcomes["first"], Outcome::Installed { .. }));
        assert!(!components.join(".dependencies-cli.json").exists());
        let outcomes = install_graph(
            &graph,
            &details,
            &first,
            &components,
            &cache,
            &json!({}),
            true,
            false,
        );
        assert!(matches!(outcomes["first"], Outcome::Installed { .. }));
        let before = fs::read(components.join(".dependencies-cli.json")).unwrap();
        let second = Fake {
            archive: archive(b"second"),
            calls: RefCell::new(Vec::new()),
        };
        let outcomes = install_graph(
            &graph,
            &details,
            &second,
            &components,
            &cache,
            &json!({}),
            false,
            true,
        );
        assert!(matches!(outcomes["first"], Outcome::Installed { .. }));
        assert_eq!(
            fs::read(components.join(".dependencies-cli.json")).unwrap(),
            before
        );
        assert_eq!(
            fs::read(components.join("first.4dbase/data")).unwrap(),
            b"second"
        );
    }

    #[test]
    fn rejects_invalid_archive_before_caching_or_replacing() {
        let temp = tempfile::tempdir().unwrap();
        let cache = Cache::open(&temp.path().join("cache")).unwrap();
        let components = temp.path().join("Components");
        fs::create_dir_all(components.join("first.4dbase")).unwrap();
        fs::write(components.join("first.4dbase/data"), b"manual").unwrap();
        let fake = Fake {
            archive: b"invalid zip".to_vec(),
            calls: RefCell::new(Vec::new()),
        };
        let (graph, details) = graph(&["first"]);
        let outcomes = install_graph(
            &graph,
            &details,
            &fake,
            &components,
            &cache,
            &json!({}),
            true,
            false,
        );
        assert!(matches!(
            outcomes["first"],
            Outcome::Failed { fatal: true, .. }
        ));
        assert_eq!(
            fs::read(components.join("first.4dbase/data")).unwrap(),
            b"manual"
        );
        assert!(cache.read(&sha256(b"invalid zip")).is_err());
    }
}
