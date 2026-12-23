use std::{
    fs::{self, File, TryLockError},
    io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use tokio::net::{UnixListener, UnixStream};

use super::InstanceMetadata;

const MAX_SOCKET_PATH_BYTES: usize = if cfg!(target_os = "macos") { 100 } else { 104 };

pub(super) fn uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: POSIX geteuid takes no arguments and cannot fail.
    unsafe { geteuid() }
}

pub(crate) fn resolve_endpoint(preferred: PathBuf) -> PathBuf {
    let bytes = preferred.as_os_str().as_encoded_bytes();
    if bytes.len() <= MAX_SOCKET_PATH_BYTES {
        return preferred;
    }

    let hash = xxhash_rust::xxh3::xxh3_64(bytes);
    let uid = uid();
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && dir.is_absolute()
        && let Ok(meta) = dir.symlink_metadata()
        && meta.is_dir()
        && meta.uid() == uid
        && meta.mode() & 0o002 == 0
    {
        let endpoint = dir.join(format!("deskdive-{hash:016x}/daemon.sock"));
        if endpoint.as_os_str().as_encoded_bytes().len() <= MAX_SOCKET_PATH_BYTES {
            return endpoint;
        }
    }
    PathBuf::from(format!("/tmp/deskdive-{uid}-{hash:016x}/daemon.sock"))
}

pub(super) fn check_endpoint(endpoint: &Path) -> io::Result<()> {
    let socket = endpoint.symlink_metadata()?;
    let directory = endpoint
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .symlink_metadata()?;
    if !directory.is_dir()
        || directory.uid() != uid()
        || directory.mode() & 0o777 != 0o700
        || !socket.file_type().is_socket()
        || socket.uid() != uid()
        || socket.mode() & 0o777 != 0o600
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) async fn connect(endpoint: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(endpoint).await?;
    if stream.peer_cred()?.uid() != uid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(stream)
}

pub(crate) struct Listener {
    socket: UnixListener,
    endpoint: PathBuf,
    identity: (u64, u64),
    lock: File,
}

impl Listener {
    pub(crate) fn bind(endpoint: PathBuf, instance: &InstanceMetadata) -> io::Result<Self> {
        let dir = endpoint
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or(io::ErrorKind::InvalidInput)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o002 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;

        // Never unlink the lock file: contenders must always lock the same inode.
        let mut lock_name = endpoint.as_os_str().to_owned();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);
        if let Ok(meta) = lock_path.symlink_metadata()
            && (!meta.is_file() || meta.uid() != uid() || meta.nlink() != 1)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path)?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => io::ErrorKind::AddrInUse.into(),
            TryLockError::Error(e) => e,
        })?;
        lock.set_permissions(fs::Permissions::from_mode(0o600))?;
        if let Ok(meta) = endpoint.symlink_metadata() {
            if !meta.file_type().is_socket() || meta.uid() != uid() {
                return Err(io::ErrorKind::AddrInUse.into());
            }
            // Leave unrelated live listeners alone, even if they do not take our lock.
            match std::os::unix::net::UnixStream::connect(&endpoint) {
                Ok(_) => return Err(io::ErrorKind::AddrInUse.into()),
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(&endpoint)?
                }
                Err(e) => return Err(e),
            }
        }
        let socket = UnixListener::bind(&endpoint)?;
        let meta = endpoint.symlink_metadata()?;
        let listener = Self {
            socket,
            endpoint,
            identity: (meta.dev(), meta.ino()),
            lock,
        };
        fs::set_permissions(&listener.endpoint, fs::Permissions::from_mode(0o600))?;
        listener.lock.set_len(0)?;
        serde_json::to_writer(&listener.lock, instance)?;
        Ok(listener)
    }

    pub(crate) async fn accept(&mut self) -> io::Result<UnixStream> {
        loop {
            let (stream, _) = self.socket.accept().await?;
            if stream.peer_cred().is_ok_and(|peer| peer.uid() == uid()) {
                return Ok(stream);
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Ok(meta) = self.endpoint.symlink_metadata()
            && meta.file_type().is_socket()
            && (meta.dev(), meta.ino()) == self.identity
        {
            let _ = fs::remove_file(&self.endpoint);
        }
        let _ = self.lock.set_len(0);
    }
}
