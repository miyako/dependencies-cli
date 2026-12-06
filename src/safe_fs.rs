use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::Dir;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

fn nofollow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

fn checked_open(options: &OpenOptions, path: &Path) -> io::Result<File> {
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    Ok(file)
}

pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    nofollow(&mut options);
    checked_open(&options, path)
}

pub(crate) fn open_directory(path: &Path) -> io::Result<Dir> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        options
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a directory",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "directory is a reparse point",
            ));
        }
    }
    Ok(Dir::from_std_file(file))
}

pub(crate) fn open_or_create_directory(path: &Path) -> io::Result<Dir> {
    fn open_path(path: &Path, allow_link: bool) -> io::Result<Dir> {
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        match open_directory(path) {
            Ok(directory) => Ok(directory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = path.file_name().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "directory has no final name")
                })?;
                let parent = open_path(path.parent().unwrap_or_else(|| Path::new(".")), true)?;
                match parent.create_dir(name) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                parent.open_dir_nofollow(name)
            }
            Err(_)
                if allow_link && std::fs::symlink_metadata(path).is_ok_and(|metadata| {
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                        metadata.file_type().is_symlink()
                            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                    }
                    #[cfg(not(windows))]
                    {
                        metadata.file_type().is_symlink()
                    }
                }) =>
            {
                open_directory(&std::fs::canonicalize(path)?)
            }
            Err(error) => Err(error),
        }
    }
    open_path(path, false)
}

pub(crate) fn open_regular_at(dir: &Dir, name: &Path) -> io::Result<cap_std::fs::File> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = dir.open_with(name, &options)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    Ok(file)
}

pub(crate) fn open_lock_at(dir: &Dir, name: &Path) -> io::Result<File> {
    let mut options = cap_std::fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .follow(FollowSymlinks::No);
    let mut result = dir.open_with(name, &options);
    // Concurrent first creation can race the no-follow lookup.
    for _ in 0..8 {
        if !result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            break;
        }
        std::thread::yield_now();
        result = dir.open_with(name, &options);
    }
    let file = result?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular lock file",
        ));
    }
    Ok(file.into_std())
}

pub(crate) fn random_name(prefix: &str) -> io::Result<String> {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(format!("{prefix}{}", hex::encode(bytes)))
}

pub(crate) fn write_atomic_at(dir: &Dir, name: &std::ffi::OsStr, data: &[u8]) -> io::Result<()> {
    let temporary = random_name(".dependencies-cli-tmp-")?;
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
    let mut file = dir.open_with(&temporary, &options)?;
    let result = file.write_all(data).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| dir.rename(&temporary, dir, name));
    if let Err(error) = result {
        return match dir.remove_file(&temporary) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(io::Error::other(format!(
                "{error}; temporary file cleanup failed: {cleanup}"
            ))),
        };
    }
    Ok(())
}

pub fn write_atomic_file(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file has no final name"))?;
    let dir = open_directory(&std::fs::canonicalize(parent)?)?;
    write_atomic_at(&dir, name, data)
}

pub(crate) fn create_random_directory(parent: &Dir, prefix: &str) -> io::Result<(String, Dir)> {
    for _ in 0..8 {
        let name = random_name(prefix)?;
        #[cfg(unix)]
        let builder = {
            use cap_std::fs::DirBuilderExt;
            let mut builder = cap_std::fs::DirBuilder::new();
            builder.mode(0o700);
            builder
        };
        #[cfg(not(unix))]
        let builder = cap_std::fs::DirBuilder::new();
        match parent.create_dir_with(&name, &builder) {
            Ok(()) => return Ok((name.clone(), parent.open_dir_nofollow(name)?)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique directory",
    ))
}

#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
pub(crate) fn rename_noreplace(
    source_dir: &Dir,
    source: &str,
    target_dir: &Dir,
    target: &str,
) -> io::Result<()> {
    if !crate::archive::portable_path_component(source)
        || !crate::archive::portable_path_component(target)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "rename requires single safe path components",
        ));
    }
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    let source = CString::new(source).map_err(io::Error::other)?;
    let target = CString::new(target).map_err(io::Error::other)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // Some musl versions do not export a renameat2 wrapper.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            source_dir.as_raw_fd(),
            source.as_ptr(),
            target_dir.as_raw_fd(),
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            source_dir.as_raw_fd(),
            source.as_ptr(),
            target_dir.as_raw_fd(),
            target.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub(crate) fn rename_noreplace(
    source_dir: &Dir,
    source: &str,
    target_dir: &Dir,
    target: &str,
) -> io::Result<()> {
    if !crate::archive::portable_path_component(source)
        || !crate::archive::portable_path_component(target)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "rename requires single safe path components",
        ));
    }
    use cap_fs_ext::OpenOptionsMaybeDirExt;
    use cap_std::fs::OpenOptionsExt;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::{
        FileRenameInformation, NtSetInformationFile, FILE_RENAME_INFORMATION,
    };
    use windows_sys::Win32::Foundation::{
        RtlNtStatusToDosError, STATUS_PENDING, WAIT_FAILED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    const DELETE_ACCESS: u32 = 0x0001_0000;
    const READ_ATTRIBUTES: u32 = 0x80;
    const ADD_FILE: u32 = 0x02;
    const ADD_SUBDIRECTORY: u32 = 0x04;
    const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
    let mut options = cap_std::fs::OpenOptions::new();
    options
        .read(true)
        .follow(FollowSymlinks::No)
        .maybe_dir(true)
        .access_mode(DELETE_ACCESS | READ_ATTRIBUTES | SYNCHRONIZE_ACCESS)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let source_file = source_dir.open_with(source, &options)?;
    let target_access = if source_file.metadata()?.is_dir() {
        ADD_SUBDIRECTORY
    } else {
        ADD_FILE
    };
    let mut target_options = cap_std::fs::OpenOptions::new();
    target_options
        .read(true)
        .maybe_dir(true)
        .access_mode(READ_ATTRIBUTES | target_access | SYNCHRONIZE_ACCESS)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let target_handle = target_dir.open_with(".", &target_options)?;
    let wide: Vec<u16> = std::ffi::OsStr::new(target).encode_wide().collect();
    let byte_len = wide
        .len()
        .checked_mul(2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target name too long"))?;
    let size = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName)
        .checked_add(byte_len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target name too long"))?
        .max(std::mem::size_of::<FILE_RENAME_INFORMATION>());
    let mut buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    // The aligned buffer includes the variable-length UTF-16 name, and both handles outlive the call.
    unsafe {
        (*info).Anonymous.ReplaceIfExists = false;
        (*info).RootDirectory = target_handle.as_raw_handle().cast();
        (*info).FileNameLength = u32::try_from(byte_len).map_err(io::Error::other)?;
        let filename = buffer
            .as_mut_ptr()
            .cast::<u8>()
            .add(std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName))
            .cast::<u16>();
        std::ptr::copy_nonoverlapping(wide.as_ptr(), filename, wide.len());
        let mut io_status: IO_STATUS_BLOCK = std::mem::zeroed();
        // The Win32 wrapper can reject relative names paired with a directory handle.
        let mut status = NtSetInformationFile(
            source_file.as_raw_handle().cast(),
            &mut io_status,
            info.cast(),
            u32::try_from(size).map_err(io::Error::other)?,
            FileRenameInformation,
        );
        if status == STATUS_PENDING {
            let wait = WaitForSingleObject(source_file.as_raw_handle().cast(), INFINITE);
            if wait == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            if wait != WAIT_OBJECT_0 {
                return Err(io::Error::other(format!(
                    "unexpected rename wait result: {wait}"
                )));
            }
            status = io_status.Anonymous.Status;
        }
        if status < 0 {
            return Err(io::Error::from_raw_os_error(
                RtlNtStatusToDosError(status) as i32
            ));
        }
        Ok(())
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
pub(crate) fn rename_noreplace(
    _source_dir: &Dir,
    _source: &str,
    _target_dir: &Dir,
    _target: &str,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic no-replace rename unavailable",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn refuses_final_symlink() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"secret").unwrap();
        symlink(temp.path().join("file"), temp.path().join("link")).unwrap();
        assert!(open_regular(&temp.path().join("link")).is_err());
        let directory = open_directory(temp.path()).unwrap();
        assert!(open_lock_at(&directory, Path::new("link")).is_err());
        assert_eq!(std::fs::read(temp.path().join("file")).unwrap(), b"secret");
    }

    #[test]
    fn atomic_write_stays_in_open_directory_and_replaces_link_not_target() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let moved = temp.path().join("moved");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("report"), b"outside").unwrap();
        symlink(outside.join("report"), root.join("report")).unwrap();
        let directory = open_directory(&root).unwrap();
        std::fs::rename(&root, &moved).unwrap();
        symlink(&outside, &root).unwrap();
        write_atomic_at(&directory, std::ffi::OsStr::new("report"), b"new").unwrap();
        assert_eq!(std::fs::read(moved.join("report")).unwrap(), b"new");
        assert_eq!(std::fs::read(outside.join("report")).unwrap(), b"outside");
    }

    #[test]
    fn rename_rejects_parent_paths() {
        let temp = tempfile::tempdir().unwrap();
        let directory = open_directory(temp.path()).unwrap();
        std::fs::write(temp.path().join("source"), b"x").unwrap();
        assert!(rename_noreplace(&directory, "source", &directory, "../outside").is_err());
        assert_eq!(std::fs::read(temp.path().join("source")).unwrap(), b"x");
    }

    #[test]
    fn allows_symlinked_ancestor_but_not_symlinked_root() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        let link = temp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        symlink(&real, &link).unwrap();
        assert!(open_or_create_directory(&link).is_err());
        open_or_create_directory(&link.join("child")).unwrap();
        assert!(real.join("child").is_dir());
    }
}

#[cfg(test)]
mod rename_tests {
    use super::*;

    #[test]
    fn moves_unicode_name_between_directories_without_replacing() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(source.join("first"), b"original").unwrap();
        let source_dir = open_directory(&source).unwrap();
        let destination_dir = open_directory(&destination).unwrap();
        let name = "component-\u{1f4a1}.4dbase";
        rename_noreplace(&source_dir, "first", &destination_dir, name).unwrap();
        std::fs::write(source.join("second"), b"other").unwrap();
        let error = rename_noreplace(&source_dir, "second", &destination_dir, name).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(destination.join(name)).unwrap(), b"original");
        assert_eq!(std::fs::read(source.join("second")).unwrap(), b"other");
    }

    #[cfg(windows)]
    #[test]
    fn open_directory_prevents_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let moved = temp.path().join("moved");
        std::fs::create_dir(&original).unwrap();
        let directory = open_directory(&original).unwrap();
        assert!(std::fs::rename(&original, &moved).is_err());
        drop(directory);
        std::fs::rename(&original, &moved).unwrap();
    }
}
