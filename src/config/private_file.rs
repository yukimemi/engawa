use std::{fs::File, io::Write, path::Path};

use anyhow::{Context, Result, ensure};

pub(crate) fn write(path: &Path, secret: &str) -> Result<()> {
    let mut file = create(path).with_context(|| format!("creating {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular output file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "output filesystem did not apply private file permissions"
        );
    }
    file.write_all(secret.as_bytes())?;
    Ok(())
}

#[cfg(not(windows))]
fn create(path: &Path) -> Result<File> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

#[cfg(windows)]
fn create(path: &Path) -> Result<File> {
    use std::os::windows::{ffi::OsStrExt, io::FromRawHandle};
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorA, SDDL_REVISION_1,
            },
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_READ_ATTRIBUTES,
            GetVolumeInformationByHandleW,
        },
        System::SystemServices::FILE_PERSISTENT_ACLS,
    };

    let path = std::path::absolute(path)?;
    // An alternate data stream would inherit the existing file's security descriptor.
    ensure!(
        path.file_name()
            .is_some_and(|n| !n.as_encoded_bytes().contains(&b':')),
        "expected a new file, not an alternate data stream"
    );
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    ensure!(!wide.contains(&0), "invalid output path");
    wide.push(0);
    // Set the protected owner-only DACL at creation, never inheriting access from
    // a shared parent directory. The recovery file must be transferable plaintext,
    // so encrypting it for this user's Windows profile (DPAPI) is not appropriate.
    // SAFETY: the NUL-terminated path and security attributes live through CreateFileW;
    // conversion allocates the descriptor with LocalAlloc and we free it exactly once.
    unsafe {
        let mut descriptor = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorA(
            c"D:P(A;;FA;;;OW)".as_ptr().cast(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let handle = CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE | FILE_READ_ATTRIBUTES,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        );
        let error = (handle == INVALID_HANDLE_VALUE).then(std::io::Error::last_os_error);
        LocalFree(descriptor);
        if let Some(error) = error {
            return Err(error.into());
        }
        let file = File::from_raw_handle(handle);
        // FAT/exFAT can accept a security descriptor but silently ignore it.
        let mut flags = 0;
        if GetVolumeInformationByHandleW(
            handle,
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        ) == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        ensure!(
            flags & FILE_PERSISTENT_ACLS != 0,
            "output filesystem does not enforce private file permissions"
        );
        Ok(file)
    }
}

#[cfg(all(test, windows))]
#[test]
fn portable_trip_file_has_a_protected_owner_only_dacl() -> Result<()> {
    use std::{ffi::CStr, os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorA, GetSecurityInfo,
                SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION,
        },
    };

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("portable.trip");
    write(&path, "fixture")?;
    assert!(write(&tmp.path().join("portable.trip:stream"), "fixture").is_err());
    let file = File::open(path)?;
    // SAFETY: the file remains open, and each output is used only on success
    // and freed with the allocator required by its Win32 function.
    let dacl = unsafe {
        let mut descriptor = null_mut();
        let error = GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        ensure!(error == 0, "reading file DACL: {error}");
        let mut sddl = null_mut();
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorA(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut sddl,
            null_mut(),
        );
        LocalFree(descriptor);
        ensure!(ok != 0, "converting file DACL");
        let dacl = CStr::from_ptr(sddl.cast()).to_string_lossy().into_owned();
        LocalFree(sddl.cast());
        dacl
    };
    let (flags, entries) = dacl.split_once('(').context("expected an explicit ACL")?;
    assert!(flags.starts_with("D:P"), "{dacl}");
    assert_eq!(entries, "A;;FA;;;OW)");
    Ok(())
}
