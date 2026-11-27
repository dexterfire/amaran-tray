use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use winapi::shared::minwindef::HKEY;
use winapi::um::winnt::{KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ};
use winapi::um::winreg::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY_CURRENT_USER,
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "AmaranTray";

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

fn open_key(access: u32) -> Option<HKEY> {
    let subkey = wide(OsStr::new(RUN_KEY));
    let mut key: HKEY = std::ptr::null_mut();
    let result = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, access, &mut key) };
    if result == 0 {
        Some(key)
    } else {
        None
    }
}

pub fn set_enabled(enabled: bool, exe: &Path) -> Result<(), String> {
    let key = open_key(KEY_SET_VALUE).ok_or_else(|| "cannot open HKCU Run key".to_string())?;
    let name = wide(OsStr::new(VALUE_NAME));

    let result = if enabled {
        let command = format!("\"{}\"", exe.display());
        let data = wide(OsStr::new(&command));
        unsafe {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                (data.len() * std::mem::size_of::<u16>()) as u32,
            )
        }
    } else {
        unsafe { RegDeleteValueW(key, name.as_ptr()) }
    };

    unsafe {
        RegCloseKey(key);
    }

    if result == 0 {
        Ok(())
    } else if !enabled && result == 2 {
        Ok(())
    } else {
        Err(format!("registry write failed: {result}"))
    }
}

pub fn is_enabled() -> bool {
    let Some(key) = open_key(KEY_QUERY_VALUE) else {
        return false;
    };
    let name = wide(OsStr::new(VALUE_NAME));
    let mut size: u32 = 0;
    let mut kind: u32 = 0;

    let probe = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::null_mut(),
            &mut size,
        )
    };

    let enabled = if probe == 0 && size > 2 {
        let mut buffer = vec![0u8; size as usize];
        let read = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                buffer.as_mut_ptr(),
                &mut size,
            )
        };
        read == 0
    } else {
        false
    };

    unsafe {
        RegCloseKey(key);
    }
    enabled
}
