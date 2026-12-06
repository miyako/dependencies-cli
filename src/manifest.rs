use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("project not found: {0}")]
    ProjectNotFound(String),
    #[error("cannot read {path}: {message}")]
    Read { path: String, message: String },
    #[error("malformed manifest {path}: {message}")]
    Malformed { path: String, message: String },
}

pub fn locate_project(path: &Path) -> Result<PathBuf, ManifestError> {
    let path = std::fs::canonicalize(path)
        .map_err(|_| ManifestError::ProjectNotFound(path.display().to_string()))?;
    if path.is_file() {
        if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("4dproject"))
        {
            return Ok(path
                .parent()
                .and_then(|p| p.parent())
                .unwrap_or(&path)
                .to_path_buf());
        }
        return Err(ManifestError::ProjectNotFound(path.display().to_string()));
    }
    if path.is_dir() {
        let project_dir = path.join("Project");
        if let Ok(entries) = project_dir.read_dir() {
            for entry in entries {
                let entry = entry.map_err(|error| ManifestError::Read {
                    path: project_dir.display().to_string(),
                    message: error.to_string(),
                })?;
                if entry.path().extension().and_then(|s| s.to_str()) == Some("4DProject") {
                    return Ok(path);
                }
            }
        }
    }
    Err(ManifestError::ProjectNotFound(path.display().to_string()))
}

pub fn load_manifest(path: &Path) -> Result<Map<String, Value>, ManifestError> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => {
            return Err(ManifestError::Read {
                path: path.display().to_string(),
                message: e.to_string(),
            })
        }
    };
    let text = String::from_utf8(text).map_err(|e| ManifestError::Malformed {
        path: path.display().to_string(),
        message: e.to_string(),
    })?;
    if text.trim().is_empty() {
        return Err(ManifestError::Malformed {
            path: path.display().to_string(),
            message: "empty file".to_string(),
        });
    }
    let value: Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
        .map_err(|e| ManifestError::Malformed {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
    let object = value.as_object().ok_or_else(|| ManifestError::Malformed {
        path: path.display().to_string(),
        message: "top level must be an object".to_string(),
    })?;
    let empty = Value::Object(Map::new());
    let dependencies = object.get("dependencies").unwrap_or(&empty);
    dependencies
        .as_object()
        .cloned()
        .ok_or_else(|| ManifestError::Malformed {
            path: path.display().to_string(),
            message: "\"dependencies\" must be an object".to_string(),
        })
}

pub fn find_environment(package: &Path) -> Option<PathBuf> {
    for folder in std::iter::once(package).chain(package.ancestors().skip(1)) {
        let candidate = folder.join("environment4d.json");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn finds_project_and_manifest_shapes() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("P");
        fs::create_dir_all(pkg.join("Project/Sources")).unwrap();
        fs::write(pkg.join("Project/P.4DProject"), "{}").unwrap();
        fs::write(
            pkg.join("Project/Sources/dependencies.json"),
            r#"{"dependencies":{"a":{"github":"o/a","tag":"1.0.0"}}}"#,
        )
        .unwrap();
        assert_eq!(
            locate_project(&pkg).unwrap(),
            fs::canonicalize(&pkg).unwrap()
        );
        let deps = load_manifest(&pkg.join("Project/Sources/dependencies.json")).unwrap();
        assert_eq!(deps.len(), 1);
    }

    #[test]
    fn rejects_wrong_top_level_shapes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dependencies.json");
        for text in ["[]", r#"{"dependencies":[]}"#, ""] {
            fs::write(&path, text).unwrap();
            assert!(load_manifest(&path).is_err(), "{text}");
        }
    }

    #[test]
    fn missing_manifest_is_empty_and_bom_is_accepted() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dependencies.json");
        assert!(load_manifest(&path).unwrap().is_empty());
        fs::write(&path, "\u{feff}{\"dependencies\":{\"a\":{}}}").unwrap();
        assert!(load_manifest(&path).unwrap().contains_key("a"));
    }

    #[test]
    fn project_folder_requires_a_project_file() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("Project")).unwrap();
        assert!(locate_project(temp.path()).is_err());
    }
}
