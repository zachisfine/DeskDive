use std::{
    fs::File,
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::Path,
    ptr::null_mut,
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_SUCCESS, GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, HLOCAL, INVALID_HANDLE_VALUE,
        LocalFree,
    },
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GRANT_ACCESS,
            GetExplicitEntriesFromAclW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            SetSecurityInfo, TRUSTEE_IS_SID,
        },
        CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
        GetLengthSid, GetSecurityDescriptorControl, GetSecurityDescriptorDacl, INHERIT_ONLY_ACE,
        INHERITED_ACE, IsValidAcl, IsValidSid, NO_INHERITANCE, OBJECT_INHERIT_ACE,
        OBJECT_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK,
        GetFileInformationByHandle, GetFileType, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
    },
};

use crate::daemon::ipc::Listener;

struct Local(HLOCAL);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: Win32 transfers ownership of each of these buffers to the caller.
        unsafe { LocalFree(self.0) };
    }
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    name.push(0);
    Ok(name)
}

fn private_descriptor() -> io::Result<Local> {
    let user = Listener::user_sid()?;
    descriptor_from_sddl(&format!("O:{user}D:P(A;;GA;;;{user})"))
}

fn private_dir_descriptor() -> io::Result<Local> {
    let user = Listener::user_sid()?;
    // Existing children need an inherited grant until their own DACLs are upgraded.
    descriptor_from_sddl(&format!("O:{user}D:P(A;OICI;GA;;;{user})"))
}

fn descriptor_from_sddl(sddl: &str) -> io::Result<Local> {
    let sddl: Vec<_> = sddl.encode_utf16().chain([0]).collect();
    let mut descriptor = null_mut();
    // SAFETY: sddl is NUL-terminated and descriptor receives a LocalFree allocation.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Local(descriptor))
}

fn attributes(descriptor: &Local) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    }
}

pub(super) fn create_private(path: &Path) -> io::Result<File> {
    create_file(path, &private_descriptor()?)
}

fn create_file(path: &Path, descriptor: &Local) -> io::Result<File> {
    let name = wide_path(path)?;
    // SAFETY: name and the self-relative descriptor outlive the call. Transfer
    // sole ownership of the successful, synchronous handle to File.
    unsafe {
        let handle = CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &attributes(descriptor),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_handle(handle))
    }
}

fn disk_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file keeps the handle live and info is writable for the call.
    unsafe {
        if GetFileType(file.as_raw_handle()) != FILE_TYPE_DISK {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(info)
}

// Inspect the original headers: converting to explicit entries can lose INHERITED_ACE.
unsafe fn check_file_grants(dacl: *mut ACL, user: PSID) -> io::Result<()> {
    // winnt.h, gated behind Win32_System_SystemServices in windows-sys.
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;
    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: the caller keeps the security descriptor and token SID alive.
    // GetAce returns an entry inside the validated ACL. Only a plain allow
    // entry with room for the user's SID can be compared as ACCESS_ALLOWED_ACE.
    unsafe {
        if dacl.is_null()
            || IsValidAcl(dacl) == 0
            || GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                AclSizeInformation,
            ) == 0
            || info.AceCount == 0
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let min_size =
            std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart) + GetLengthSid(user) as usize;
        for index in 0..info.AceCount {
            let mut ace = null_mut();
            if GetAce(dacl, index, &mut ace) == 0 || ace.is_null() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let header = &*ace.cast::<ACE_HEADER>();
            if u32::from(header.AceFlags) & INHERITED_ACE != 0
                || header.AceType == ACCESS_DENIED_ACE_TYPE
            {
                continue;
            }
            if header.AceType != ACCESS_ALLOWED_ACE_TYPE || usize::from(header.AceSize) < min_size {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let sid = (&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast();
            if IsValidSid(sid) == 0 || EqualSid(sid, user) == 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
    }
    Ok(())
}

fn with_acl<T>(
    file: &File,
    f: impl FnOnce(PSID, PSID, *mut ACL, u16) -> io::Result<T>,
) -> io::Result<T> {
    Listener::with_user_sid(|user| {
        let mut owner = null_mut();
        let mut dacl = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: owner and dacl point into the returned descriptor. Keep both
        // allocations and the token SID alive through all trustee comparisons.
        unsafe {
            let status = GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut descriptor,
            );
            if status != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            let descriptor = Local(descriptor);
            if owner.is_null() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let mut control = 0;
            let mut revision = 0;
            if GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) == 0 {
                return Err(io::Error::last_os_error());
            }
            f(user, owner, dacl, control)
        }
    })
}

fn has_private_acl(file: &File) -> io::Result<bool> {
    let is_dir = disk_info(file)?.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let allowed_inheritance = if is_dir {
        OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE | INHERIT_ONLY_ACE
    } else {
        NO_INHERITANCE
    };
    with_acl(file, |user, owner, dacl, control| {
        // SAFETY: with_acl keeps both SIDs and the DACL alive through this check.
        unsafe {
            if EqualSid(owner, user) == 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if control & SE_DACL_PROTECTED == 0 {
                return Ok(false);
            }
            if dacl.is_null() || IsValidAcl(dacl) == 0 || (*dacl).AceCount == 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let mut count = 0;
            let mut entries = null_mut();
            let status = GetExplicitEntriesFromAclW(dacl, &mut count, &mut entries);
            if status != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            let _entries = Local(entries.cast());
            if entries.is_null() || count != u32::from((*dacl).AceCount) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            for entry in std::slice::from_raw_parts(entries, count as usize) {
                let trustee = entry.Trustee;
                if entry.grfAccessMode != GRANT_ACCESS
                    || entry.grfInheritance & !allowed_inheritance != 0
                    || trustee.TrusteeForm != TRUSTEE_IS_SID
                    || trustee.ptstrName.is_null()
                    || EqualSid(trustee.ptstrName.cast(), user) == 0
                    // Windows can map the descriptor's GA to file-specific rights.
                    || !matches!(entry.grfAccessPermissions, GENERIC_ALL | FILE_ALL_ACCESS)
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
            }
        }
        Ok(true)
    })
}

pub(super) fn verify_private(file: &File, require_single_link: bool) -> io::Result<()> {
    let info = disk_info(file)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0
        || (require_single_link && info.nNumberOfLinks != 1)
        || !has_private_acl(file)?
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) fn upgrade_file(path: &Path) -> io::Result<()> {
    let file = File::options()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let info = disk_info(&file)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 || info.nNumberOfLinks != 1 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    upgrade_inherited_acl(path, &file, false, &private_descriptor()?)?;
    verify_private(&file, true)
}

pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        super::create_private_dir(parent)?;
    }
    let name = wide_path(path)?;
    let descriptor = private_dir_descriptor()?;
    let mut access = FILE_READ_ATTRIBUTES | READ_CONTROL;
    // SAFETY: name and descriptor stay live throughout creation.
    let existing = unsafe { CreateDirectoryW(name.as_ptr(), &attributes(&descriptor)) } == 0;
    if existing {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
        access |= WRITE_DAC;
    }
    let dir = File::options()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if disk_info(&dir)?.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if existing {
        upgrade_inherited_acl(path, &dir, true, &descriptor)?;
    }
    if !has_private_acl(&dir)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn upgrade_inherited_acl(
    path: &Path,
    file: &File,
    is_dir: bool,
    descriptor: &Local,
) -> io::Result<()> {
    with_acl(file, |user, owner, dacl, control| {
        if control & SE_DACL_PROTECTED != 0 {
            return Ok(());
        }
        // Elevated tokens can default to a group owner. Only an inherited
        // store may be reassigned, and explicit grants must still name the user.
        // SAFETY: with_acl and with_token_owner_sid keep their SIDs live.
        let user_owned = unsafe {
            let owned = EqualSid(owner, user) != 0;
            if !owned && !Listener::with_token_owner_sid(|sid| Ok(EqualSid(owner, sid) != 0))? {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            check_file_grants(dacl, user)?;
            owned
        };
        if user_owned {
            return set_dacl(
                file,
                descriptor,
                PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
            );
        }

        // Only a token-owner migration needs WRITE_OWNER. Check that the path
        // still names the object whose owner and grants we inspected.
        let flags = if is_dir {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
        let owner_handle = File::options()
            .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC | WRITE_OWNER)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | flags)
            .open(path)?;
        let original = disk_info(file)?;
        let reopened = disk_info(&owner_handle)?;
        if (reopened.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != is_dir
            || (!is_dir && reopened.nNumberOfLinks != 1)
            || reopened.dwVolumeSerialNumber != original.dwVolumeSerialNumber
            || reopened.nFileIndexHigh != original.nFileIndexHigh
            || reopened.nFileIndexLow != original.nFileIndexLow
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        set_dacl(
            &owner_handle,
            descriptor,
            PROTECTED_DACL_SECURITY_INFORMATION,
            user,
        )
    })
}

fn set_dacl(
    file: &File,
    descriptor: &Local,
    protection: OBJECT_SECURITY_INFORMATION,
    owner: PSID,
) -> io::Result<()> {
    let mut dacl = null_mut();
    let mut present = 0;
    let mut defaulted = 0;
    // SAFETY: descriptor owns the DACL. The caller passes either null or the
    // user SID held live by with_acl until SetSecurityInfo returns.
    unsafe {
        if GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) == 0 {
            return Err(io::Error::last_os_error());
        }
        if present == 0 || dacl.is_null() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut info = DACL_SECURITY_INFORMATION | protection;
        if !owner.is_null() {
            info |= OWNER_SECURITY_INFORMATION;
        }
        let status = SetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            info,
            owner,
            null_mut(),
            dacl,
            null_mut(),
        );
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }
    Ok(())
}

#[cfg(test)]
fn dacl_control(file: &File) -> io::Result<u16> {
    with_acl(file, |_, _, _, control| Ok(control))
}

#[cfg(test)]
fn owner_sid(file: &File) -> io::Result<Vec<u8>> {
    with_acl(file, |_, owner, _, _| {
        // SAFETY: copy the owner SID before with_acl releases its descriptor.
        let bytes =
            unsafe { std::slice::from_raw_parts(owner.cast(), GetLengthSid(owner) as usize) };
        Ok(bytes.to_vec())
    })
}

#[test]
fn inherited_directory_upgrades_to_a_private_user_acl() -> io::Result<()> {
    use std::{fs, io::Write};

    let root = tempfile::tempdir()?;
    let path = root.path().join("legacy");
    fs::create_dir(&path)?;
    let config = path.join("deskdive.toml");
    let ledger = path.join("usage-2026-12-22.jsonl");
    let log = path.join("daemon.log");
    fs::write(&config, b"version=1\n")?;
    fs::write(&ledger, b"{}\n")?;
    fs::write(&log, b"old\n")?;
    let dir = File::options()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)?;
    assert_eq!(dacl_control(&dir)? & SE_DACL_PROTECTED, 0);
    create_private_dir(&path)?;
    assert!(has_private_acl(&dir)?);
    assert_eq!(fs::read(config)?, b"version=1\n");
    verify_private(&super::open_private_upgrading(&ledger)?, true)?;
    assert_eq!(fs::read(ledger)?, b"{}\n");
    let mut output = super::append_private_upgrading(&log)?;
    output.write_all(b"new\n")?;
    verify_private(&output, true)?;
    assert_eq!(fs::read(log)?, b"old\nnew\n");
    Ok(())
}

#[test]
fn inherited_files_upgrade_only_on_opt_in_and_keep_their_bytes() -> io::Result<()> {
    use std::io::Write;
    let root = tempfile::tempdir()?;
    for append in [false, true] {
        let path = root.path().join(if append { "log" } else { "ledger" });
        let mut original = File::create(&path)?;
        original.write_all(b"old")?;
        assert_eq!(dacl_control(&original)? & SE_DACL_PROTECTED, 0);
        assert_eq!(
            verify_private(&original, true).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(dacl_control(&original)? & SE_DACL_PROTECTED, 0);
        if append {
            super::append_private_upgrading(&path)?.write_all(b"+new")?;
        } else {
            super::open_private_upgrading(&path)?;
        }
        assert_ne!(dacl_control(&original)? & SE_DACL_PROTECTED, 0);
        verify_private(&original, true)?;
        assert_eq!(
            std::fs::read(path)?,
            if append { &b"old+new"[..] } else { b"old" }
        );
    }
    Ok(())
}

#[test]
fn user_owned_files_and_directories_upgrade_without_write_owner() -> io::Result<()> {
    use windows_sys::Win32::Security::UNPROTECTED_DACL_SECURITY_INFORMATION;

    let root = tempfile::tempdir()?;
    let dir = root.path().join("store");
    let path = dir.join("memory.md");
    create_private_dir(&dir)?;
    create_private(&path)?;
    let user = Listener::user_sid()?;
    let acl = descriptor_from_sddl(&format!("D:(D;;WO;;;{user})(A;;GA;;;{user})"))?;
    for target in [&dir, &path] {
        let handle = File::options()
            .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(target)?;
        set_dacl(
            &handle,
            &acl,
            UNPROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
        )?;
        assert_eq!(dacl_control(&handle)? & SE_DACL_PROTECTED, 0);
    }
    create_private_dir(&dir)?;
    verify_private(&super::open_private_upgrading(&path)?, true)
}

#[test]
fn upgrade_refuses_links_and_explicit_grants_before_dacl_changes() -> io::Result<()> {
    use windows_sys::Win32::Security::UNPROTECTED_DACL_SECURITY_INFORMATION;
    let root = tempfile::tempdir()?;
    let user = Listener::user_sid()?;
    for name in ["linked", "WD", "SY", "BA"] {
        let path = root.path().join(name);
        std::fs::write(&path, b"old")?;
        let file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        if name == "linked" {
            std::fs::hard_link(&path, root.path().join("alias"))?;
        } else {
            set_dacl(
                &file,
                &descriptor_from_sddl(&format!("D:(A;;GA;;;{user})(A;;GR;;;{name})"))?,
                UNPROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
            )?;
        }
        let before_owner = owner_sid(&file)?;
        let before = dacl_control(&file)?;
        assert_eq!(before & SE_DACL_PROTECTED, 0);
        for result in [
            super::open_private_upgrading(&path),
            super::append_private_upgrading(&path),
        ] {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
        assert_eq!(owner_sid(&file)?, before_owner);
        assert_eq!(dacl_control(&file)?, before);
        assert_eq!(std::fs::read(path)?, b"old");
    }
    Ok(())
}

#[test]
fn rejects_unprotected_dacl_and_access_granted_to_everyone() -> io::Result<()> {
    use windows_sys::Win32::Security::UNPROTECTED_DACL_SECURITY_INFORMATION;

    let root = tempfile::tempdir()?;
    // Even a user-only grant inherited from a private directory needs protection.
    let dir = root.path().join("store");
    create_private_dir(&dir)?;
    let path = dir.join("unprotected");
    create_private(&path)?;
    let unprotected = File::options()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)?;
    verify_private(&unprotected, true)?;
    // CreateFileW can protect an explicit DACL even when its SDDL omits P.
    set_dacl(
        &unprotected,
        &private_descriptor()?,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
        null_mut(),
    )?;
    let control = dacl_control(&unprotected)?;
    assert_eq!(control & SE_DACL_PROTECTED, 0);

    let user = Listener::user_sid()?;
    let shared = create_file(
        &dir.join("shared"),
        &descriptor_from_sddl(&format!("O:{user}D:P(A;;GA;;;{user})(A;;GR;;;WD)"))?,
    )?;
    assert_ne!(dacl_control(&shared)? & SE_DACL_PROTECTED, 0);

    let results =
        [&unprotected, &shared].map(|file| verify_private(file, true).map_err(|e| e.kind()));
    assert_eq!(results, [Err(io::ErrorKind::PermissionDenied); 2]);
    super::open_private_upgrading(&path)?;
    verify_private(&unprotected, true)?;
    Ok(())
}

#[test]
fn rejects_unexpected_owner_access_mask() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let user = Listener::user_sid()?;
    let file = create_file(
        &root.path().join("limited"),
        &descriptor_from_sddl(&format!("O:{user}D:P(A;;GRGW;;;{user})"))?,
    )?;
    assert_eq!(
        verify_private(&file, true).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    Ok(())
}
