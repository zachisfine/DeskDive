//! Local storage for a single authorized Still Export.

use crate::{config::ScreenshotSettings, desktop::FRAME_HISTORY_BYTES, private_fs};
use image::{ImageDecoder, ImageError, Limits, codecs::png::PngDecoder};
use std::{
    fs,
    io::{self, Cursor, Write},
    path::{Component, Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SaveError {
    #[error("Still export is not provisioned")]
    NotProvisioned,
    #[error("Invalid still PNG")]
    InvalidPng,
    #[error("Still image exceeds the size limit")]
    TooLarge,
    #[error("Still export was cancelled")]
    Cancelled,
    #[error("Unsafe still export destination")]
    UnsafePath,
    #[error("Still export failed ({0})")]
    Io(io::ErrorKind),
}

impl From<io::Error> for SaveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl From<ImageError> for SaveError {
    fn from(error: ImageError) -> Self {
        match error {
            ImageError::Limits(_) => Self::TooLarge,
            _ => Self::InvalidPng,
        }
    }
}

/// Dropping an unpublished export discards the temporary file.
#[must_use]
pub struct PendingScreenshot {
    configured: PathBuf,
    #[cfg(target_os = "linux")]
    directory: fs::File,
    file: fs::File,
    temp: PathBuf,
    target: PathBuf,
    cancel: CancellationToken,
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), SaveError> {
    if cancel.is_cancelled() {
        return Err(SaveError::Cancelled);
    }
    Ok(())
}

fn checked_metadata(path: &Path) -> Result<fs::Metadata, SaveError> {
    match private_fs::reject_link(path) {
        Ok(Some(meta)) => Ok(meta),
        Ok(None) => Err(SaveError::Io(io::ErrorKind::NotFound)),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(SaveError::UnsafePath),
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
fn check_identity(original: &fs::File, current: fs::Metadata) -> Result<(), SaveError> {
    use std::os::unix::fs::MetadataExt;
    let original = original.metadata()?;
    if (current.dev(), current.ino()) != (original.dev(), original.ino()) {
        return Err(SaveError::UnsafePath);
    }
    Ok(())
}

// Pin each component before resolving the next. The retained directory
// descriptor also anchors cleanup if the configured path is later redirected.
#[cfg(target_os = "linux")]
fn open_directory(dir: &Path) -> Result<(fs::File, PathBuf), SaveError> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

    let mut options = fs::File::options();
    options
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW);
    let mut path = PathBuf::from("/");
    let mut handle = options.open(&path)?;
    for part in dir.components() {
        if part == Component::RootDir {
            continue;
        }
        let next = path.join(part);
        let meta = checked_metadata(&next)?;
        if !meta.is_dir() {
            return Err(SaveError::UnsafePath);
        }
        handle = options.open(next)?;
        check_identity(&handle, meta)?;
        path = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
    }
    Ok((handle, path))
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn normalize_macos_root(
    dir: PathBuf,
    read_link: impl Fn(&str) -> Option<PathBuf>,
) -> Result<PathBuf, SaveError> {
    for (root, expected) in [
        ("/var", "private/var"),
        ("/tmp", "private/tmp"),
        ("/etc", "private/etc"),
    ] {
        if let Ok(rest) = dir.strip_prefix(root)
            && let Some(target) = read_link(root)
        {
            if target.as_os_str() != expected {
                return Err(SaveError::UnsafePath);
            }
            return Ok(Path::new("/").join(target).join(rest));
        }
    }
    Ok(dir)
}

#[cfg(not(target_os = "linux"))]
fn checked_directory(dir: &Path) -> Result<PathBuf, SaveError> {
    let mut path = PathBuf::new();
    for part in dir.components() {
        path.push(part);
        if let Component::Normal(_) = part
            && !checked_metadata(&path)?.is_dir()
        {
            return Err(SaveError::UnsafePath);
        }
    }
    Ok(path)
}

fn validate_png(png: &[u8]) -> Result<(), SaveError> {
    if png.len() > FRAME_HISTORY_BYTES {
        return Err(SaveError::TooLarge);
    }
    // The decoder stops at the end of the image data. Walk chunk boundaries
    // so the first IEND must also end the file, even for concatenated PNGs.
    let mut chunks = png.get(8..).ok_or(SaveError::InvalidPng)?;
    while let Some((size, rest)) = chunks.split_first_chunk::<4>() {
        if rest.starts_with(b"IEND") {
            break;
        }
        let length = u32::from_be_bytes(*size) as usize;
        chunks = chunks
            .get(length.saturating_add(12)..)
            .ok_or(SaveError::InvalidPng)?;
    }
    if chunks != b"\0\0\0\0IEND\xaeB\x60\x82" {
        return Err(SaveError::InvalidPng);
    }
    let mut limits = Limits::default();
    limits.max_alloc = Some(FRAME_HISTORY_BYTES as u64);
    let decoder = PngDecoder::with_limits(Cursor::new(png), limits)?;
    if decoder.is_apng()? {
        return Err(SaveError::InvalidPng);
    }
    // Even a palette or grayscale PNG represents an RGBA source frame.
    let (width, height) = decoder.dimensions();
    let bytes = decoder.total_bytes();
    if u64::from(width) * u64::from(height) > (FRAME_HISTORY_BYTES / 4) as u64
        || bytes > FRAME_HISTORY_BYTES as u64
    {
        return Err(SaveError::TooLarge);
    }
    decoder.read_image(&mut vec![0; bytes as usize])?;
    Ok(())
}

/// Stage one authorized PNG in the operator's existing directory. The encoded
/// data and source raster must each fit [`FRAME_HISTORY_BYTES`]. Run this and
/// [`PendingScreenshot::commit`] on a blocking worker with the Turn's token.
pub fn stage_png(
    settings: &ScreenshotSettings,
    png: &[u8],
    cancel: &CancellationToken,
) -> Result<PendingScreenshot, SaveError> {
    let dir = settings
        .dir
        .as_deref()
        .filter(|dir| !dir.to_string_lossy().trim().is_empty())
        .ok_or(SaveError::NotProvisioned)?;
    check_cancel(cancel)?;
    validate_png(png)?;
    check_cancel(cancel)?;
    let configured = std::path::absolute(dir)?;
    #[cfg(target_os = "macos")]
    let configured = normalize_macos_root(configured, |root| fs::read_link(root).ok())?;
    #[cfg(target_os = "linux")]
    let (directory, dir) = open_directory(&configured)?;
    #[cfg(not(target_os = "linux"))]
    let dir = checked_directory(&configured)?;
    let name = format!("deskdive-{}", Uuid::new_v4());
    let temp = dir.join(format!(".{name}.tmp"));
    let mut pending = PendingScreenshot {
        configured,
        #[cfg(target_os = "linux")]
        directory,
        file: private_fs::create_private(&temp)?,
        temp,
        target: dir.join(format!("{name}.png")),
        cancel: cancel.clone(),
    };
    pending.file.write_all(png)?;
    pending.file.sync_all()?;
    check_cancel(cancel)?;
    Ok(pending)
}

impl PendingScreenshot {
    fn check_temp(&self) -> Result<(), SaveError> {
        #[cfg(not(target_os = "linux"))]
        checked_directory(&self.configured)?;
        let current = checked_metadata(&self.temp)?;
        if !current.is_file() {
            return Err(SaveError::UnsafePath);
        }
        #[cfg(unix)]
        check_identity(&self.file, current)?;
        Ok(())
    }

    /// Publish atomically without replacing an existing name. Success carries no path.
    pub fn commit(self) -> Result<(), SaveError> {
        // Publication adds a second link until Drop removes the temporary name.
        private_fs::verify_private(&self.file, true).map_err(|_| SaveError::UnsafePath)?;
        #[cfg(target_os = "linux")]
        check_identity(
            &self.directory,
            open_directory(&self.configured)?.0.metadata()?,
        )?;
        self.check_temp()?;
        check_cancel(&self.cancel)?;
        fs::hard_link(&self.temp, &self.target)?;
        Ok(())
    }
}

impl Drop for PendingScreenshot {
    fn drop(&mut self) {
        if self.check_temp().is_ok() {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};
    use std::{fs, io::Cursor, path::Path};

    fn png() -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        RgbaImage::from_pixel(2, 1, Rgba([12, 34, 56, 255]))
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn settings(dir: &Path) -> ScreenshotSettings {
        ScreenshotSettings {
            dir: Some(dir.canonicalize().unwrap()),
        }
    }

    #[test]
    fn no_provision_refuses_before_io() {
        for dir in [None, Some("".into()), Some("  ".into())] {
            let settings = ScreenshotSettings { dir };
            assert!(matches!(
                stage_png(&settings, &png(), &CancellationToken::new()),
                Err(SaveError::NotProvisioned)
            ));
        }
    }

    #[test]
    fn missing_directory_returns_only_a_sanitized_error() {
        let root = tempfile::tempdir().unwrap();
        let settings = ScreenshotSettings {
            dir: Some(root.path().canonicalize().unwrap().join("private-folder")),
        };
        let error = stage_png(&settings, &png(), &CancellationToken::new())
            .err()
            .unwrap();
        assert_eq!(error, SaveError::Io(io::ErrorKind::NotFound));
        assert!(!format!("{error} {error:?}").contains("private-folder"));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn saves_original_bytes_to_unique_png_names() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let bytes = png();
        for _ in 0..2 {
            let pending = stage_png(&settings, &bytes, &CancellationToken::new()).unwrap();
            assert_eq!(pending.commit(), Ok(()));
        }
        let files: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(files.len(), 2);
        for entry in files {
            let path = entry.unwrap().path();
            assert_eq!(path.extension().unwrap(), "png");
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }

    #[test]
    fn rejects_invalid_or_truncated_png_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let valid = png();
        let mut damaged = valid.clone();
        let idat = damaged.windows(4).position(|tag| tag == b"IDAT").unwrap();
        damaged[idat + 4] ^= 1;
        for input in [
            b"not png".as_slice(),
            &valid[..valid.len() - 1],
            &damaged,
            &valid.repeat(2),
        ] {
            assert!(matches!(
                stage_png(&settings, input, &CancellationToken::new()),
                Err(SaveError::InvalidPng)
            ));
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn caps_encoded_bytes_and_source_raster_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let mut compressed = Cursor::new(Vec::new());
        image::GrayImage::new(4096, 4097)
            .write_to(&mut compressed, ImageFormat::Png)
            .unwrap();
        let oversized = vec![0; FRAME_HISTORY_BYTES + 1];
        for bytes in [&oversized, compressed.get_ref()] {
            assert!(matches!(
                stage_png(&settings, bytes, &CancellationToken::new()),
                Err(SaveError::TooLarge)
            ));
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn cancellation_before_staging_or_publication_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let cancel = CancellationToken::new();
        let pending = stage_png(&settings, &png(), &cancel).unwrap();
        cancel.cancel();
        assert_eq!(pending.commit(), Err(SaveError::Cancelled));
        assert!(matches!(
            stage_png(&settings, &png(), &cancel),
            Err(SaveError::Cancelled)
        ));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn dropping_unpublished_export_removes_temp() {
        let dir = tempfile::tempdir().unwrap();
        let pending = stage_png(&settings(dir.path()), &png(), &CancellationToken::new()).unwrap();
        let mut files = fs::read_dir(dir.path()).unwrap();
        let temp = files.next().unwrap().unwrap().path();
        assert_ne!(temp.extension().unwrap(), "png");
        assert!(files.next().is_none());
        drop(pending);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn refuses_an_extra_link_before_publication_and_cleans_only_the_temp() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = png();
        let pending = stage_png(&settings(dir.path()), &bytes, &CancellationToken::new()).unwrap();
        let alias = dir.path().join("alias");
        fs::hard_link(&pending.temp, &alias).unwrap();
        assert_eq!(pending.commit(), Err(SaveError::UnsafePath));
        assert_eq!(fs::read(alias).unwrap(), bytes);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn rechecks_private_mode_before_publication() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let pending = stage_png(&settings(dir.path()), &png(), &CancellationToken::new()).unwrap();
        fs::set_permissions(&pending.temp, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(pending.commit(), Err(SaveError::UnsafePath));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn collision_preserves_existing_file_and_cleans_temp() {
        let dir = tempfile::tempdir().unwrap();
        let pending = stage_png(&settings(dir.path()), &png(), &CancellationToken::new()).unwrap();
        let target = dir.path().join(pending.target.file_name().unwrap());
        fs::write(&target, b"prior export").unwrap();
        assert_eq!(
            pending.commit(),
            Err(SaveError::Io(io::ErrorKind::AlreadyExists))
        );
        assert_eq!(fs::read(target).unwrap(), b"prior export");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_fails_finalization_and_cleans_temp() {
        let dir = tempfile::tempdir().unwrap();
        let pending = stage_png(&settings(dir.path()), &png(), &CancellationToken::new()).unwrap();
        let target = dir.path().join(pending.target.file_name().unwrap());
        let missing = dir.path().join("must-not-be-created");
        std::os::unix::fs::symlink(&missing, &target).unwrap();
        assert_eq!(
            pending.commit(),
            Err(SaveError::Io(io::ErrorKind::AlreadyExists))
        );
        assert_eq!(fs::read_link(target).unwrap(), missing);
        assert!(!missing.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn macos_root_aliases_require_exact_link_targets() {
        for name in ["var", "tmp", "etc"] {
            let dir = PathBuf::from(format!("/{name}/folder"));
            assert_eq!(
                normalize_macos_root(dir.clone(), |root| Some(format!("private{root}").into())),
                Ok(PathBuf::from(format!("/private/{name}/folder")))
            );
            assert_eq!(
                normalize_macos_root(dir.clone(), |_| Some("private/other".into())),
                Err(SaveError::UnsafePath)
            );
            assert_eq!(normalize_macos_root(dir.clone(), |_| None), Ok(dir));
        }
        for dir in ["/private/var/folders", "/tmp2", "/usr/var"] {
            assert_eq!(
                normalize_macos_root(dir.into(), |_| unreachable!()),
                Ok(dir.into())
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn stages_under_tmp_but_rejects_nested_links() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let stage = |path| {
            stage_png(
                &ScreenshotSettings { dir: Some(path) },
                &png(),
                &CancellationToken::new(),
            )
        };
        let pending = stage(dir.path().to_owned()).unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(pending.configured, dir.path().canonicalize().unwrap());
        pending.commit().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(matches!(stage(link), Err(SaveError::UnsafePath)));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_directory_and_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = root.join("real");
        let link = root.join("link");
        fs::create_dir_all(real.join("child")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        for path in [link.clone(), link.join("child")] {
            let settings = ScreenshotSettings { dir: Some(path) };
            assert!(matches!(
                stage_png(&settings, &png(), &CancellationToken::new()),
                Err(SaveError::UnsafePath)
            ));
        }
        assert_eq!(fs::read_dir(&real).unwrap().count(), 1);
        assert_eq!(fs::read_dir(real.join("child")).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn swapped_directory_cannot_redirect_publication_or_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let configured = dir.path().join("configured");
        let moved = dir.path().join("moved");
        let other = dir.path().join("other");
        fs::create_dir(&configured).unwrap();
        fs::create_dir(&other).unwrap();
        let pending = stage_png(&settings(&configured), &png(), &CancellationToken::new()).unwrap();
        let unrelated = other.join(pending.temp.file_name().unwrap());
        fs::write(&unrelated, b"unrelated").unwrap();
        fs::rename(&configured, &moved).unwrap();
        std::os::unix::fs::symlink(&other, &configured).unwrap();
        assert_eq!(pending.commit(), Err(SaveError::UnsafePath));
        assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
        assert_eq!(fs::read_dir(moved).unwrap().count(), 0);
        assert_eq!(fs::read_dir(other).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn replaced_temp_is_neither_published_nor_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path());
        let victim = dir.path().join("prior");
        fs::write(&victim, b"preserve").unwrap();
        for symlink in [true, false] {
            let pending = stage_png(&settings, &png(), &CancellationToken::new()).unwrap();
            let temp = dir.path().join(pending.temp.file_name().unwrap());
            fs::remove_file(&temp).unwrap();
            if symlink {
                std::os::unix::fs::symlink(&victim, &temp).unwrap();
            } else {
                fs::write(&temp, b"unrelated").unwrap();
            }
            assert_eq!(pending.commit(), Err(SaveError::UnsafePath));
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
            assert!(temp.symlink_metadata().is_ok());
            fs::remove_file(temp).unwrap();
        }
        assert_eq!(fs::read(victim).unwrap(), b"preserve");
    }
}
