#![cfg(windows)]
//! Generic Windows credentials owned by the current Windows user.

use std::io;
use std::ptr::{NonNull, null_mut};

use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_MAX_GENERIC_TARGET_NAME_LENGTH, CRED_PERSIST_LOCAL_MACHINE,
    CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW, CredWriteW,
};

pub const MAX_PASSWORD_BYTES: usize = CRED_MAX_CREDENTIAL_BLOB_SIZE as usize;

struct Credential(NonNull<CREDENTIALW>);

impl Drop for Credential {
    fn drop(&mut self) {
        // CredReadW owns all of the returned data through this one allocation.
        unsafe { CredFree(self.0.as_ptr().cast()) };
    }
}

fn target_name(name: &str) -> io::Result<Vec<u16>> {
    let mut name: Vec<_> = name.encode_utf16().collect();
    if name.is_empty()
        || name.len() > CRED_MAX_GENERIC_TARGET_NAME_LENGTH as usize
        || name.contains(&0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid credential name",
        ));
    }
    name.push(0);
    Ok(name)
}

pub fn write_password(target: &str, password: &str) -> io::Result<()> {
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES || password.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid SIP password",
        ));
    }
    let mut target = target_name(target)?;
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        CredentialBlobSize: password.len() as u32,
        CredentialBlob: password.as_bytes().as_ptr().cast_mut(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    // CredWriteW reads these buffers during the call. The values outlive it.
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn read_password(target: &str) -> io::Result<Option<String>> {
    let target = target_name(target)?;
    let mut credential = null_mut();
    // The target is NUL-terminated and CredReadW stores an owned pointer in credential.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let credential = Credential(NonNull::new(credential).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Windows credential data",
        )
    })?);
    // The structure and blob remain valid until Credential drops the allocation.
    let data = unsafe { credential.0.as_ref() };
    let size = data.CredentialBlobSize as usize;
    if data.CredentialBlob.is_null() || size == 0 || size > MAX_PASSWORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Windows credential data",
        ));
    }
    let password = unsafe { std::slice::from_raw_parts(data.CredentialBlob, size) };
    let password = std::str::from_utf8(password)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(password.to_owned()))
}
