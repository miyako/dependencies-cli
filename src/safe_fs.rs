use std::fs::{File, OpenOptions};
use std::io;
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

pub(crate) fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    nofollow(&mut options);
    checked_open(&options, path)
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
        assert!(open_lock(&temp.path().join("link")).is_err());
        assert_eq!(std::fs::read(temp.path().join("file")).unwrap(), b"secret");
    }
}
