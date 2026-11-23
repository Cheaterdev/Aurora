//! Windows: turns console echo off with the console mode and restores it.
//! One of the few places with `unsafe`: it calls the console API directly.

use std::io;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
};

/// Echo is off while this lives. `new` fails when standard input is not a console.
pub struct EchoOff {
    handle: *mut core::ffi::c_void,
    mode: u32,
}

impl EchoOff {
    pub fn new() -> io::Result<EchoOff> {
        // SAFETY: plain calls into the console API; the handle is only used
        // after being checked, and `mode` is a valid out-pointer.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut mode = 0_u32;
            if GetConsoleMode(handle, &mut mode) == 0 {
                return Err(io::Error::last_os_error());
            }
            if SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(EchoOff { handle, mode })
        }
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        // SAFETY: the handle and mode came from `new`.
        unsafe {
            SetConsoleMode(self.handle, self.mode);
        }
    }
}
