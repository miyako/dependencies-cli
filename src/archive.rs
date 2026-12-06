use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::Dir;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
#[cfg(any(unix, test))]
use std::fs;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use zip::ZipArchive;

pub const MAX_ARCHIVE: u64 = 1 << 30;
pub const MAX_EXTRACTED: u64 = 2 << 30;
pub const MAX_ENTRIES: usize = 50_000;
pub const MAX_COMPRESSION_RATIO: u64 = 1_000;
const RATIO_GRACE_BYTES: u64 = 1 << 20;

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

fn validate_entry_ranges(
    mut ranges: Vec<(u64, u64)>,
    central_start: u64,
    archive_size: u64,
) -> Result<(), ArchiveError> {
    ranges.sort_unstable_by_key(|range| range.0);
    let mut previous_end = 0;
    for (start, end) in ranges {
        if start >= end || start < previous_end || end > central_start || end > archive_size {
            return Err(ArchiveError::Unsafe(
                "overlapping or invalid ZIP entry ranges".into(),
            ));
        }
        previous_end = end;
    }
    Ok(())
}

fn ensure_directories(root: &Dir, parts: &[&str]) -> Result<Dir, ArchiveError> {
    let mut directory = root
        .try_clone()
        .map_err(|error| ArchiveError::Io(error.to_string()))?;
    for part in parts {
        let next = match directory.open_dir_nofollow(part) {
            Ok(next) => next,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match directory.create_dir(part) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(ArchiveError::Io(error.to_string())),
                }
                directory
                    .open_dir_nofollow(part)
                    .map_err(|error| ArchiveError::Io(error.to_string()))?
            }
            Err(error) => return Err(ArchiveError::Io(error.to_string())),
        };
        directory = next;
    }
    Ok(directory)
}

fn package_form_dir(root: &Dir) -> Result<bool, ArchiveError> {
    fn contains(dir: &Dir, extension: &str) -> Result<bool, ArchiveError> {
        for entry in dir
            .entries()
            .map_err(|error| ArchiveError::Io(error.to_string()))?
        {
            let entry = entry.map_err(|error| ArchiveError::Io(error.to_string()))?;
            if entry
                .file_type()
                .map_err(|error| ArchiveError::Io(error.to_string()))?
                .is_file()
                && Path::new(&entry.file_name())
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.eq_ignore_ascii_case(extension))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    if contains(root, "4dz")? {
        return Ok(true);
    }
    for (name, extension) in [("Project", "4dproject"), ("Contents", "4dz")] {
        match root.open_dir_nofollow(name) {
            Ok(dir) if contains(&dir, extension)? => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(ArchiveError::Io(error.to_string())),
        }
    }
    Ok(false)
}

pub fn safe_extract(archive: &Path, dest: &Path) -> Result<PathBuf, ArchiveError> {
    let file =
        crate::safe_fs::open_regular(archive).map_err(|e| ArchiveError::Io(e.to_string()))?;
    let archive_size = file
        .metadata()
        .map_err(|e| ArchiveError::Io(e.to_string()))?
        .len();
    if archive_size > MAX_ARCHIVE {
        return Err(ArchiveError::TooLarge);
    }
    let parent_path = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_path =
        std::fs::canonicalize(parent_path).map_err(|error| ArchiveError::Io(error.to_string()))?;
    let parent = crate::safe_fs::open_directory(&parent_path)
        .map_err(|error| ArchiveError::Io(error.to_string()))?;
    let name = dest
        .file_name()
        .ok_or_else(|| ArchiveError::Io("invalid extraction destination".into()))?;
    parent
        .create_dir(name)
        .map_err(|error| ArchiveError::Io(error.to_string()))?;
    let directory = parent
        .open_dir_nofollow(name)
        .map_err(|error| ArchiveError::Io(error.to_string()))?;
    let nested = extract_into(file, archive_size, &directory)?;
    Ok(nested.map_or_else(|| dest.to_path_buf(), |name| dest.join(name)))
}

pub(crate) fn safe_extract_bytes(
    archive: &[u8],
    dest: &Dir,
) -> Result<Option<String>, ArchiveError> {
    if archive.len() as u64 > MAX_ARCHIVE {
        return Err(ArchiveError::TooLarge);
    }
    extract_into(std::io::Cursor::new(archive), archive.len() as u64, dest)
}

fn extract_into<R: Read + Seek>(
    file: R,
    archive_size: u64,
    dest: &Dir,
) -> Result<Option<String>, ArchiveError> {
    let mut zip = ZipArchive::new(file).map_err(|e| ArchiveError::Malformed(e.to_string()))?;
    if zip.len() > MAX_ENTRIES {
        return Err(ArchiveError::TooLarge);
    }
    let mut compressed_total = 0u64;
    let mut ranges = Vec::with_capacity(zip.len());
    let mut central_start = archive_size;
    for index in 0..zip.len() {
        let entry = zip
            .by_index(index)
            .map_err(|error| ArchiveError::Malformed(error.to_string()))?;
        if !entry.is_dir() {
            compressed_total = compressed_total
                .checked_add(entry.compressed_size())
                .ok_or(ArchiveError::TooLarge)?;
        }
        central_start = central_start.min(entry.central_header_start());
        let start = entry.header_start();
        let data_start = entry.data_start();
        let end = data_start
            .checked_add(entry.compressed_size())
            .ok_or(ArchiveError::TooLarge)?;
        if data_start < start.saturating_add(30) {
            return Err(ArchiveError::Malformed("invalid ZIP local header".into()));
        }
        ranges.push((start, end));
    }
    validate_entry_ranges(ranges, central_start, archive_size)?;
    let archive_ratio_limit = compressed_total
        .saturating_mul(MAX_COMPRESSION_RATIO)
        .max(RATIO_GRACE_BYTES);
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
            ensure_directories(dest, &parts)?;
            continue;
        }
        if entry.size() > MAX_EXTRACTED.saturating_sub(extracted) {
            return Err(ArchiveError::TooLarge);
        }
        let entry_ratio_limit = entry
            .compressed_size()
            .saturating_mul(MAX_COMPRESSION_RATIO)
            .max(RATIO_GRACE_BYTES);
        if entry.size() > entry_ratio_limit {
            return Err(ArchiveError::Unsafe(format!(
                "{name}: compression ratio exceeds limit"
            )));
        }
        let parent = ensure_directories(dest, &parts[..parts.len() - 1])?;
        let mut options = cap_std::fs::OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        let mut output = parent
            .open_with(parts[parts.len() - 1], &options)
            .map_err(|e| ArchiveError::Io(e.to_string()))?;
        let mut buffer = [0; 65536];
        let mut entry_extracted = 0u64;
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
            entry_extracted = entry_extracted
                .checked_add(count as u64)
                .ok_or(ArchiveError::TooLarge)?;
            if extracted > MAX_EXTRACTED {
                return Err(ArchiveError::TooLarge);
            }
            if extracted > archive_ratio_limit || entry_extracted > entry_ratio_limit {
                return Err(ArchiveError::Unsafe(format!(
                    "{name}: compression ratio exceeds limit"
                )));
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
            output
                .set_permissions(cap_std::fs::Permissions::from_std(
                    fs::Permissions::from_mode((mode & 0o777) | 0o600),
                ))
                .map_err(|e| ArchiveError::Io(e.to_string()))?;
        }
    }
    let children: Vec<_> = dest
        .entries()
        .map_err(|e| ArchiveError::Io(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| ArchiveError::Io(error.to_string()))?
        .into_iter()
        .filter(|e| e.file_name() != "__MACOSX")
        .collect();
    let nested = if children.len() == 1
        && children[0]
            .file_type()
            .map_err(|e| ArchiveError::Io(e.to_string()))?
            .is_dir()
        && Path::new(&children[0].file_name())
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("4dbase"))
    {
        Some(
            children[0]
                .file_name()
                .into_string()
                .map_err(|_| ArchiveError::Unsafe("non-UTF-8 component name".into()))?,
        )
    } else {
        None
    };
    let root = match &nested {
        Some(name) => dest
            .open_dir_nofollow(name)
            .map_err(|error| ArchiveError::Io(error.to_string()))?,
        None => dest
            .try_clone()
            .map_err(|error| ArchiveError::Io(error.to_string()))?,
    };
    if !package_form_dir(&root)? {
        return Err(ArchiveError::NotComponent);
    }
    Ok(nested)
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
    fn rejects_extreme_expansion_but_allows_small_highly_compressed_files() {
        for (size, accepted) in [(512 * 1024, true), (8 * 1024 * 1024, false)] {
            let temp = tempfile::tempdir().unwrap();
            let archive = temp.path().join("archive.zip");
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer
                .start_file("c.4dbase/Project/c.4DProject", options)
                .unwrap();
            writer.write_all(b"{}").unwrap();
            writer.start_file("c.4dbase/zeros", options).unwrap();
            writer.write_all(&vec![0; size]).unwrap();
            fs::write(&archive, writer.finish().unwrap().into_inner()).unwrap();
            let result = safe_extract(&archive, &temp.path().join("extract"));
            if accepted {
                assert!(result.is_ok());
            } else {
                assert!(matches!(result, Err(ArchiveError::Unsafe(_))));
            }
        }
    }

    #[test]
    fn rejects_overlapping_headers_and_data_but_allows_adjacent_entries() {
        assert!(validate_entry_ranges(vec![(0, 40), (40, 80)], 100, 120).is_ok());
        assert!(validate_entry_ranges(vec![(0, 40), (35, 80)], 100, 120).is_err());
        assert!(validate_entry_ranges(vec![(0, 40), (0, 40)], 100, 120).is_err());
        assert!(validate_entry_ranges(vec![(0, 110)], 100, 120).is_err());
    }

    #[test]
    fn rejects_zip_entries_with_a_shared_local_header() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("archive.zip");
        let mut bytes = zip_bytes(&[("a", b"first"), ("b", b"second")]);
        let headers: Vec<_> = bytes
            .windows(4)
            .enumerate()
            .filter_map(|(index, bytes)| (bytes == b"PK\x01\x02").then_some(index))
            .collect();
        assert_eq!(headers.len(), 2);
        let first = bytes[headers[0] + 42..headers[0] + 46].to_vec();
        bytes[headers[1] + 42..headers[1] + 46].copy_from_slice(&first);
        fs::write(&archive, bytes).unwrap();
        assert!(safe_extract(&archive, &temp.path().join("extract")).is_err());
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
