// The entry of the NSIS installer in the list of installed apps.

use std::io;
use std::path::PathBuf;
use std::ptr;

use semver::Version;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\pxlspool";

pub fn uninstaller() -> Option<PathBuf> {
    let command = read(KEY, "UninstallString")?;
    Some(PathBuf::from(command.trim_matches('"')))
}

pub fn set_display_version(version: &Version) -> io::Result<()> {
    write(KEY, "DisplayVersion", &version.to_string())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn read(key: &str, name: &str) -> Option<String> {
    let mut value = vec![0u16; 32768];
    let mut size = (value.len() * 2) as u32;
    // SAFETY: key and name are NUL-terminated UTF-16, and size is the length of value in bytes. Windows
    // terminates the text and writes its length, with the terminator, to size.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            value.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    value.truncate((size as usize / 2).saturating_sub(1));
    String::from_utf16(&value).ok()
}

fn write(key: &str, name: &str, value: &str) -> io::Result<()> {
    let value = wide(value);
    // SAFETY: key and name are NUL-terminated UTF-16, and the size is the length of value in bytes.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            REG_SZ,
            value.as_ptr().cast(),
            (value.len() * 2) as u32,
        )
    };
    match status {
        ERROR_SUCCESS => Ok(()),
        error => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::RegDeleteTreeW;

    #[test]
    fn a_written_text_is_read_back() {
        let key = format!(r"Software\pxlspool-test-{}", std::process::id());
        assert_eq!(read(&key, "Text"), None);
        for text in ["1.0.0", "\"C:\\A folder\\uninstall.exe\"", ""] {
            write(&key, "Text", text).unwrap();
            assert_eq!(read(&key, "Text").as_deref(), Some(text));
        }
        // SAFETY: the key is NUL-terminated UTF-16 and belongs to this test.
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&key).as_ptr()) };
        assert_eq!(status, ERROR_SUCCESS);
    }
}
