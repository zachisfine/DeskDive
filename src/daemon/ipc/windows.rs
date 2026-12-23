use std::{
    ffi::{CStr, c_void},
    io,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    ptr::null_mut,
    time::Duration,
};

use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, HANDLE, LocalFree};

use super::InstanceMetadata;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit_handle: i32,
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetTokenInformation(
        token: HANDLE,
        class: i32,
        data: *mut c_void,
        size: u32,
        used: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidA(sid: *mut c_void, text: *mut *mut u8) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorA(
        sddl: *const u8,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        handle: HANDLE,
        kind: i32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn EqualSid(first: *mut c_void, second: *mut c_void) -> i32;
}

pub(crate) fn with_user_sid<T>(f: impl FnOnce(*mut c_void) -> io::Result<T>) -> io::Result<T> {
    const TOKEN_USER: i32 = 1;
    with_token_sid(TOKEN_USER, f)
}

fn with_token_owner_sid<T>(f: impl FnOnce(*mut c_void) -> io::Result<T>) -> io::Result<T> {
    const TOKEN_OWNER: i32 = 4;
    with_token_sid(TOKEN_OWNER, f)
}

fn with_token_sid<T>(class: i32, f: impl FnOnce(*mut c_void) -> io::Result<T>) -> io::Result<T> {
    // GetCurrentProcessToken() is an inline SDK pseudo-handle.
    const PROCESS_TOKEN: HANDLE = -4isize as HANDLE;
    // TOKEN_USER and TOKEN_OWNER both start with a PSID. Reserve space for
    // the larger TOKEN_USER header and its SID (SECURITY_MAX_SID_SIZE = 68).
    let mut data = [0usize; 2 + 68usize.div_ceil(size_of::<usize>())];
    let mut used = 0;
    // SAFETY: The aligned buffer covers both fields and remains live through f.
    unsafe {
        if GetTokenInformation(
            PROCESS_TOKEN,
            class,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut used,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        f(*data.as_ptr().cast::<*mut c_void>())
    }
}

pub(crate) fn user_sid() -> io::Result<String> {
    with_user_sid(|sid| {
        let mut text = null_mut();
        // SAFETY: sid is valid for this call. Win32 allocates a NUL-terminated
        // SID string, released immediately after constructing the SDDL.
        unsafe {
            if ConvertSidToStringSidA(sid, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let user = CStr::from_ptr(text.cast()).to_string_lossy().into_owned();
            LocalFree(text.cast());
            Ok(user)
        }
    })
}

fn create(endpoint: &Path, sddl: &str, first: bool) -> io::Result<NamedPipeServer> {
    let mut attrs = SecurityAttributes {
        length: size_of::<SecurityAttributes>() as u32,
        descriptor: null_mut(),
        inherit_handle: 0,
    };
    // SAFETY: bind supplies NUL-terminated SDDL. Both attrs and its
    // self-relative descriptor remain valid until CreateNamedPipe returns.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorA(
            sddl.as_ptr(),
            1,
            &mut attrs.descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let result = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(endpoint, (&raw mut attrs).cast());
        LocalFree(attrs.descriptor);
        result
    }
}

pub(crate) struct Listener {
    endpoint: PathBuf,
    sddl: String,
    next: NamedPipeServer,
}

impl Listener {
    pub(crate) fn bind(endpoint: PathBuf, _: &InstanceMetadata) -> io::Result<Self> {
        if !endpoint.starts_with(r"\\.\pipe") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let user = user_sid()?;
        let sddl = format!("O:{user}D:P(A;;GA;;;{user})\0");
        let next = create(&endpoint, &sddl, true)?;
        Ok(Self {
            endpoint,
            sddl,
            next,
        })
    }

    pub(crate) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        self.next.connect().await?;
        let next = create(&self.endpoint, &self.sddl, false)?;
        Ok(std::mem::replace(&mut self.next, next))
    }

    // ipc re-exports Listener but keeps its transport module private.
    pub(crate) fn with_user_sid<T>(f: impl FnOnce(*mut c_void) -> io::Result<T>) -> io::Result<T> {
        with_user_sid(f)
    }

    pub(crate) fn with_token_owner_sid<T>(
        f: impl FnOnce(*mut c_void) -> io::Result<T>,
    ) -> io::Result<T> {
        with_token_owner_sid(f)
    }

    pub(crate) fn user_sid() -> io::Result<String> {
        user_sid()
    }
}

fn check_owner(pipe: &NamedPipeClient) -> io::Result<()> {
    const SE_KERNEL_OBJECT: i32 = 6;
    const OWNER_SECURITY_INFORMATION: u32 = 1;
    with_user_sid(|sid| {
        let mut owner = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: The handle stays open. The returned SID belongs to descriptor
        // and is compared before the allocation is released.
        unsafe {
            let error = GetSecurityInfo(
                pipe.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            );
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            let same_user = !owner.is_null() && EqualSid(owner, sid) != 0;
            LocalFree(descriptor);
            if !same_user {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(())
    })
}

pub(super) async fn connect(endpoint: &Path) -> io::Result<NamedPipeClient> {
    if !endpoint.starts_with(r"\\.\pipe") {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        match ClientOptions::new().open(endpoint) {
            Ok(pipe) => {
                check_owner(&pipe)?;
                return Ok(pipe);
            }
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => return Err(e),
        }
    }
}
