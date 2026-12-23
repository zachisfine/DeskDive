//! Private files shared by local stores. Check the opened handle before any I/O.
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, File},
    io,
    path::Path,
};

#[cfg(windows)]
mod windows;

pub(crate) fn reject_link(path: &Path) -> io::Result<Option<fs::Metadata>> {
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    #[cfg(windows)]
    if meta.file_attributes()
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if meta.is_symlink() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(Some(meta))
}

#[cfg(unix)]
fn require_owner(meta: &fs::Metadata) -> io::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Create missing directories and restrict the app-owned leaf directory.
pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    reject_link(path)?;
    #[cfg(unix)]
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let meta = dir.metadata()?;
        require_owner(&meta)?;
        if meta.mode() & 0o777 != 0o700 {
            dir.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    #[cfg(windows)]
    windows::create_private_dir(path)
}

/// Exclusively create a new file. Never truncate an existing destination.
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    #[cfg(windows)]
    let file = windows::create_private(path)?;
    verify_private(&file, true)?;
    Ok(file)
}

pub(crate) fn verify_private(file: &File, require_single_link: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        let meta = file.metadata()?;
        require_owner(&meta)?;
        if !meta.is_file()
            || meta.mode() & 0o777 != 0o600
            || (require_single_link && meta.nlink() != 1)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
    #[cfg(windows)]
    windows::verify_private(file, require_single_link)
}

pub(crate) fn open_private(path: &Path) -> io::Result<File> {
    open(path, false)
}

pub(crate) fn append_private(path: &Path) -> io::Result<File> {
    open(path, true)
}

pub(crate) fn open_private_upgrading(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    windows::upgrade_file(path)?;
    open_private(path)
}

pub(crate) fn append_private_upgrading(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    if reject_link(path)?.is_some() {
        windows::upgrade_file(path)?;
    }
    append_private(path)
}

fn open(path: &Path, append: bool) -> io::Result<File> {
    match reject_link(path)? {
        Some(meta) if !meta.is_file() => return Err(io::ErrorKind::InvalidData.into()),
        // Reopen in append mode even if we won a race to create the daily file.
        None if append => match create_private(path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        },
        _ => {}
    }
    let mut options = File::options();
    options.read(true).append(append);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path)?;
    verify_private(&file, true)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    #[test]
    fn private_creation_is_exclusive_and_append_never_overwrites() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("store").join("ledger");
        create_private_dir(&dir)?;
        create_private_dir(&dir)?;
        let path = dir.join("daily");
        assert!(reject_link(&path)?.is_none());
        assert_eq!(
            open_private(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        append_private(&path)?.write_all(b"one")?;
        assert_eq!(
            create_private(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let mut file = append_private(&path)?;
        file.rewind()?;
        file.write_all(b"two")?;
        assert_eq!(fs::read(&path)?, b"onetwo");
        verify_private(&open_private(&path)?, true)?;
        #[cfg(unix)]
        {
            assert_eq!(dir.metadata()?.mode() & 0o777, 0o700);
            assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
        }
        Ok(())
    }

    #[test]
    fn single_link_policy_checks_the_open_handle() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("memory");
        let file = create_private(&path)?;
        fs::hard_link(&path, root.path().join("alias"))?;
        verify_private(&file, false)?;
        assert_eq!(
            verify_private(&file, true).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(open_private(&path).is_err());
        assert!(append_private(&path).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_non_files_and_changed_permissions() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        assert!(verify_private(&File::open(root.path())?, false).is_err());
        let path = root.path().join("data");
        let file = create_private(&path)?;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
        assert_eq!(
            verify_private(&file, false).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(open_private(&path).is_err());
        assert!(append_private(&path).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_directory_file_and_dangling_symlinks() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let link = root.path().join("link");
        symlink(root.path(), &link)?;
        assert!(create_private_dir(&link).is_err());
        fs::remove_file(&link)?;
        let target = root.path().join("target");
        symlink(&target, &link)?;
        assert!(create_private(&link).is_err());
        assert!(append_private(&link).is_err());
        assert!(!target.exists());
        create_private(&target)?.write_all(b"original")?;
        assert_eq!(
            reject_link(&link).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(open_private(&link).is_err());
        assert!(append_private(&link).is_err());
        assert_eq!(fs::read(target)?, b"original");
        Ok(())
    }
}
