use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use zip::ZipArchive;

pub const MAX_ARCHIVE: u64 = 1 << 30;
pub const MAX_EXTRACTED: u64 = 2 << 30;
pub const MAX_ENTRIES: usize = 50_000;

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("archive exceeds size limit")]
    TooLarge,
    #[error("unsafe archive entry: {0}")]
    Unsafe(String),
    #[error("archive is not a recognised 4D component package")]
    NotComponent,
    #[error("archive is malformed: {0}")]
    Malformed(String),
    #[error("filesystem error: {0}")]
    Io(String),
}

pub fn sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn portable_path_component(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || name.ends_with(['.', ' '])
        || name.chars().any(|character| character.is_control())
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    !(matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem.strip_prefix("COM").is_some_and(|suffix| {
        matches!(
            suffix,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    }) || stem.strip_prefix("LPT").is_some_and(|suffix| {
        matches!(
            suffix,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    }))
}

pub fn sha256_file(path: &Path) -> Result<String, ArchiveError> {
    let mut file =
        crate::safe_fs::open_regular(path).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| ArchiveError::Io(e.to_string()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn package_form(root: &Path) -> bool {
    root.join("Project").is_dir()
        && root
            .join("Project")
            .read_dir()
            .map(|entries| {
                entries.flatten().any(|e| {
                    e.path()
                        .extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case("4dproject"))
                })
            })
            .unwrap_or(false)
        || root
            .read_dir()
            .map(|entries| {
                entries.flatten().any(|entry| {
                    entry
                        .path()
                        .extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case("4dz"))
                })
            })
            .unwrap_or(false)
        || root.join("Contents").is_dir()
            && root
                .join("Contents")
                .read_dir()
                .map(|entries| {
                    entries.flatten().any(|e| {
                        e.path()
                            .extension()
                            .and_then(|s| s.to_str())
                            .is_some_and(|s| s.eq_ignore_ascii_case("4dz"))
                    })
                })
                .unwrap_or(false)
}

pub fn safe_extract(archive: &Path, dest: &Path) -> Result<PathBuf, ArchiveError> {
    let file =
        crate::safe_fs::open_regular(archive).map_err(|e| ArchiveError::Io(e.to_string()))?;
    if file
        .metadata()
        .map_err(|e| ArchiveError::Io(e.to_string()))?
        .len()
        > MAX_ARCHIVE
    {
        return Err(ArchiveError::TooLarge);
    }
    fs::create_dir(dest).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let mut zip = ZipArchive::new(file).map_err(|e| ArchiveError::Malformed(e.to_string()))?;
    if zip.len() > MAX_ENTRIES {
        return Err(ArchiveError::TooLarge);
    }
    let mut extracted = 0u64;
    let mut entries = HashSet::new();
    let mut kinds = HashMap::<String, bool>::new();
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|e| ArchiveError::Malformed(e.to_string()))?;
        let name = entry.name().to_owned();
        let parts: Vec<_> = name.trim_end_matches('/').split('/').collect();
        if name.starts_with('/')
            || name.contains('\\')
            || name.contains(':')
            || name.len() > 4096
            || parts.len() > 128
            || parts
                .iter()
                .any(|part| part.len() > 255 || !portable_path_component(part))
        {
            return Err(ArchiveError::Unsafe(name));
        }
        let is_dir = entry.is_dir();
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170000;
            if !matches!(kind, 0 | 0o100000 | 0o040000)
                || (kind == 0o040000 && !is_dir)
                || (kind == 0o100000 && is_dir)
            {
                return Err(ArchiveError::Unsafe(name));
            }
        }
        let key = parts.join("/").to_lowercase();
        if !entries.insert(key.clone()) {
            return Err(ArchiveError::Unsafe(name));
        }
        for i in 1..parts.len() {
            let parent = parts[..i].join("/").to_lowercase();
            if kinds.get(&parent) == Some(&false) {
                return Err(ArchiveError::Unsafe(name));
            }
            kinds.entry(parent).or_insert(true);
        }
        if kinds.get(&key).is_some_and(|existing| *existing != is_dir) {
            return Err(ArchiveError::Unsafe(name));
        }
        kinds.insert(key, is_dir);
        if name.starts_with("__MACOSX/") || name.ends_with("/.DS_Store") || name == ".DS_Store" {
            continue;
        }
        if is_dir {
            fs::create_dir_all(dest.join(&name)).map_err(|e| ArchiveError::Io(e.to_string()))?;
            continue;
        }
        if entry.size() > MAX_EXTRACTED.saturating_sub(extracted) {
            return Err(ArchiveError::TooLarge);
        }
        let target = dest.join(&name);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| ArchiveError::Io(e.to_string()))?;
        }
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| ArchiveError::Io(e.to_string()))?;
        let mut buffer = [0; 65536];
        loop {
            let count = entry
                .read(&mut buffer)
                .map_err(|e| ArchiveError::Malformed(e.to_string()))?;
            if count == 0 {
                break;
            }
            extracted = extracted
                .checked_add(count as u64)
                .ok_or(ArchiveError::TooLarge)?;
            if extracted > MAX_EXTRACTED {
                return Err(ArchiveError::TooLarge);
            }
            output
                .write_all(&buffer[..count])
                .map_err(|e| ArchiveError::Io(e.to_string()))?;
        }
        output
            .flush()
            .map_err(|e| ArchiveError::Io(e.to_string()))?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode((mode & 0o777) | 0o600))
                .map_err(|e| ArchiveError::Io(e.to_string()))?;
        }
    }
    let children: Vec<_> = fs::read_dir(dest)
        .map_err(|e| ArchiveError::Io(e.to_string()))?
        .flatten()
        .filter(|e| e.file_name() != "__MACOSX")
        .collect();
    let root = if children.len() == 1
        && children[0].path().is_dir()
        && children[0]
            .path()
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("4dbase"))
    {
        children[0].path()
    } else {
        dest.to_path_buf()
    };
    if !package_form(&root) {
        return Err(ArchiveError::NotComponent);
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut bytes);
            let options = zip::write::SimpleFileOptions::default();
            for (name, data) in entries {
                zip.start_file(*name, options).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        bytes.into_inner()
    }

    #[test]
    fn unwraps_and_accepts_wrapped_component() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("a.zip");
        fs::write(
            &archive,
            zip_bytes(&[
                ("c.4dbase/Project/c.4DProject", b"{}"),
                ("c.4dbase/Project/Sources/m.4dm", b"//"),
            ]),
        )
        .unwrap();
        let root = safe_extract(&archive, &temp.path().join("extract")).unwrap();
        assert!(root.ends_with("c.4dbase"));
        assert!(root.join("Project/c.4DProject").is_file());
    }

    #[test]
    fn rejects_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("a.zip");
        fs::write(&archive, zip_bytes(&[("../evil", b"x")])).unwrap();
        assert!(matches!(
            safe_extract(&archive, &temp.path().join("extract")),
            Err(ArchiveError::Unsafe(_))
        ));
    }

    #[test]
    fn rejects_nonportable_duplicate_and_colliding_paths() {
        for names in [
            vec!["C:/evil"],
            vec!["safe\\evil"],
            vec!["Same", "same"],
            vec!["file", "file/child"],
            vec!["file/child", "file"],
            vec!["component/NUL.txt"],
            vec!["component/COM¹"],
            vec!["component/CONOUT$"],
            vec!["component/a?b"],
        ] {
            let temp = tempfile::tempdir().unwrap();
            let archive = temp.path().join("a.zip");
            let entries: Vec<_> = names.iter().map(|name| (*name, b"x".as_slice())).collect();
            fs::write(&archive, zip_bytes(&entries)).unwrap();
            assert!(
                matches!(
                    safe_extract(&archive, &temp.path().join("extract")),
                    Err(ArchiveError::Unsafe(_))
                ),
                "{names:?}"
            );
        }
    }

    #[test]
    fn refuses_existing_extraction_directory() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("a.zip");
        fs::write(
            &archive,
            zip_bytes(&[("c.4dbase/Project/c.4DProject", b"{}")]),
        )
        .unwrap();
        fs::create_dir(temp.path().join("extract")).unwrap();
        assert!(safe_extract(&archive, &temp.path().join("extract")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_archive() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("archive.zip");
        fs::write(
            &archive,
            zip_bytes(&[("c.4dbase/Project/c.4DProject", b"{}")]),
        )
        .unwrap();
        let link = temp.path().join("archive-link.zip");
        symlink(&archive, &link).unwrap();
        assert!(safe_extract(&link, &temp.path().join("extract")).is_err());
        assert!(!temp.path().join("extract").exists());
    }
}
