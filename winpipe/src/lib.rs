#![cfg(windows)]
//! Bridge access is limited to the softphone user and local service accounts.

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::null_mut;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub const NAME: &str = r"\\.\pipe\Streetblock.SipTapi.v1";

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // The token handle is owned by this guard.
        unsafe { CloseHandle(self.0) };
    }
}

struct Allocated(*mut c_void);

impl Drop for Allocated {
    fn drop(&mut self) {
        // The Win32 conversion routines allocate the value with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

fn process_sid() -> io::Result<String> {
    let mut raw = null_mut();
    // Both calls use the process pseudo-handle and write a token into raw.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Handle(raw);
    let mut size = 0;
    // The first query asks for the buffer size. The second buffer is pointer-aligned.
    unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut size) };
    if size < size_of::<TOKEN_USER>() as u32 {
        return Err(io::Error::last_os_error());
    }
    let mut data = vec![0_usize; (size as usize).div_ceil(size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            data.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut raw_sid = null_mut();
    // The SID pointer lives inside the returned TOKEN_USER until data is dropped.
    let user = unsafe { &*data.as_ptr().cast::<TOKEN_USER>() };
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut raw_sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _sid = Allocated(raw_sid.cast());
    // ConvertSidToStringSidW guarantees a NUL-terminated UTF-16 SID.
    let digits = (0..)
        .take_while(|&index| unsafe { *raw_sid.add(index) } != 0)
        .count();
    let value = unsafe { std::slice::from_raw_parts(raw_sid, digits) };
    String::from_utf16(value).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub fn create() -> io::Result<NamedPipeServer> {
    let sid = process_sid()?;
    // TAPISRV commonly runs as NetworkService. LocalSystem is also supported.
    let sddl: Vec<u16> = format!("D:P(A;;GA;;;SY)(A;;GA;;;NS)(A;;GA;;;{sid})")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut descriptor = null_mut();
    // Win32 builds a self-contained descriptor from the terminated SDDL string.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let _descriptor = Allocated(descriptor);
    let mut attributes: SECURITY_ATTRIBUTES = unsafe { zeroed() };
    attributes.nLength = size_of::<SECURITY_ATTRIBUTES>() as u32;
    attributes.lpSecurityDescriptor = descriptor;
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .max_instances(1);
    // The descriptor and attributes live through creation of the pipe.
    unsafe {
        options.create_with_security_attributes_raw(
            NAME,
            (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
        )
    }
}
