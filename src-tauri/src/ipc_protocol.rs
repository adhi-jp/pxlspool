// The wire format shared by the app (pipe server) and pxlspool-cli, plus the pipe name and owner checks.
// Both binaries compile this one file, so the format cannot drift apart.

use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::ptr;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HANDLE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    CopySid, EqualSid, GetLengthSid, GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

// The fixed part of the pipe name. The Windows user's SID is appended to give each user a separate pipe
// (for example: \\.\pipe\pxlspool-S-1-5-21-...).
pub const PIPE_NAME_PREFIX: &str = r"\\.\pipe\pxlspool-";

// The name of the pipe this user's pxlspool uses.
pub fn pipe_name(user: &UserSid) -> String {
    format!("{PIPE_NAME_PREFIX}{}", user.text())
}

// A Windows user's SID. Used for the pipe name and for checking the owner of the pipe.
pub struct UserSid {
    // The SID itself. A SID must sit on a 4-byte boundary, so it is copied into a sequence of u32.
    sid: Vec<u32>,
    // A string in the form S-1-5-21-...
    text: String,
}

impl UserSid {
    // The Windows user running this process. The SID is the same even when running as administrator.
    pub fn current() -> io::Result<Self> {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: GetCurrentProcess returns a pseudo handle that does not need to be closed.
        // An opened handle is written to token only on success.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: token is the handle just opened, with no other owner. From here on OwnedHandle
        // closes it exactly once on every path.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };

        let mut length = 0u32;
        // SAFETY: Passes no buffer and receives only the required size in length. This call
        // normally fails with ERROR_INSUFFICIENT_BUFFER, so the return value is not checked.
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                ptr::null_mut(),
                0,
                &mut length,
            )
        };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        // TOKEN_USER contains a pointer, so the allocation is aligned to a pointer boundary.
        let mut buffer = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
        // SAFETY: buffer is at least length bytes and aligned to a pointer boundary.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: A successful GetTokenInformation(TokenUser) writes a TOKEN_USER at the start of buffer,
        // and its Sid points to a SID inside the same buffer. buffer lives until the copy is done.
        unsafe {
            let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            Self::copy_from(sid)
        }
    }

    // A SID from a string such as S-1-5-18.
    #[cfg(test)]
    pub fn parse(text: &str) -> io::Result<Self> {
        use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;

        let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let mut sid: PSID = ptr::null_mut();
        // SAFETY: wide is NUL-terminated UTF-16. Only on success is a SID allocated with LocalAlloc
        // written to sid.
        if unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: sid is the SID just allocated with LocalAlloc and is not freed elsewhere.
        let sid = unsafe { LocalMemory::new(sid) };
        // SAFETY: sid is a valid SID and is not freed until the copy is done.
        unsafe { Self::copy_from(sid.as_ptr()) }
    }

    // The caller guarantees that sid points to a valid SID that is not freed during the call.
    unsafe fn copy_from(sid: PSID) -> io::Result<Self> {
        // SAFETY: sid is a valid SID by the caller's guarantee.
        let length = unsafe { GetLengthSid(sid) };
        let mut copied = vec![0u32; (length as usize).div_ceil(size_of::<u32>())];
        // SAFETY: copied is at least length bytes and aligned to the 4-byte boundary a SID needs.
        if unsafe { CopySid(length, copied.as_mut_ptr().cast(), sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut text: *mut u16 = ptr::null_mut();
        // SAFETY: sid is a valid SID. Only on success is NUL-terminated UTF-16 allocated with LocalAlloc
        // written to text.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: text is the string just allocated with LocalAlloc and is not freed elsewhere.
        let allocation = unsafe { LocalMemory::new(text.cast()) };
        let text = allocation.as_ptr().cast::<u16>();
        // SAFETY: text is NUL-terminated UTF-16 and stays valid until allocation frees it.
        let wide = unsafe {
            let length = (0..).take_while(|&index| *text.add(index) != 0).count();
            std::slice::from_raw_parts(text, length)
        };
        let text = String::from_utf16(wide)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(Self { sid: copied, text })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    fn as_psid(&self) -> PSID {
        self.sid.as_ptr().cast_mut().cast()
    }

    // The caller guarantees that other points to a valid SID.
    unsafe fn equals(&self, other: PSID) -> bool {
        // SAFETY: self.sid is a SID copied with CopySid, and EqualSid does not modify it.
        // other is a valid SID by the caller's guarantee.
        unsafe { EqualSid(self.as_psid(), other) != 0 }
    }
}

// Whether the owner of the connected pipe is user. Checked after connecting and before sending, so that
// no request goes to a pipe of another user who created the name first.
// pipe must be a handle opened with access (read) that includes READ_CONTROL.
pub fn pipe_owned_by(pipe: &impl AsHandle, user: &UserSid) -> io::Result<bool> {
    let mut owner: PSID = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: pipe is a handle that stays open for the call. Only the owner is queried, and NULL is
    // passed for the unused outputs. The descriptor returned on success is freed exactly once by the
    // LocalMemory below, and owner points into it.
    let status = unsafe {
        GetSecurityInfo(
            pipe.as_handle().as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    // SAFETY: descriptor was allocated with LocalAlloc and returned by GetSecurityInfo,
    // and is not freed elsewhere.
    let _descriptor = unsafe { LocalMemory::new(descriptor) };
    if owner.is_null() {
        return Ok(false);
    }
    // SAFETY: owner is a SID inside _descriptor, valid until _descriptor frees it at the end of this function.
    Ok(unsafe { user.equals(owner) })
}

// Memory that Windows allocated with LocalAlloc and returned. Freed with LocalFree when dropped.
pub struct LocalMemory(*mut c_void);

impl LocalMemory {
    // The caller guarantees that pointer is memory to be freed with LocalFree (or NULL)
    // and that it is not freed elsewhere.
    pub unsafe fn new(pointer: *mut c_void) -> Self {
        Self(pointer)
    }

    pub fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for LocalMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: By the guarantee of the caller of new, this memory may be freed once with LocalFree.
            unsafe { LocalFree(self.0) };
        }
    }
}

// settings.json and the start overrides use the same (lowercase) names.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
    Lossless,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Low,
    Standard,
    High,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    Monitor { monitor_index: usize },
    Window { hwnd: usize },
    // Physical-pixel rectangle, origin at the monitor's top-left. Width and height are even, 2 or more.
    Region {
        monitor_index: usize,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
}

// Each connection exchanges one line of this request (JSON) and one line of response (JSON).
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    // Fields from codec on are optional. Omitted fields use the settings saved in the app, and
    // without output the file is created in the save folder with an automatic name.
    Start {
        target: Option<CaptureTarget>,
        max_duration_secs: u64,
        #[serde(default)]
        codec: Option<Codec>,
        #[serde(default)]
        preset: Option<Preset>,
        #[serde(default)]
        fps: Option<u32>,
        #[serde(default)]
        with_audio: Option<bool>,
        #[serde(default)]
        with_cursor: Option<bool>,
        #[serde(default)]
        output: Option<PathBuf>,
    },
    Stop,
    Status,
    ListMonitors,
    ListWindows,
    // The second launch of pxlspool asks the running app to bring its main window to the front.
    // Never sent from the CLI.
    Show,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_request_wire_format_carries_target_and_time_limit() {
        let window: Request = serde_json::from_str(
            r#"{"cmd":"start","target":{"kind":"window","hwnd":42},"max_duration_secs":5}"#,
        )
        .unwrap();
        assert_eq!(
            window,
            Request::Start {
                target: Some(CaptureTarget::Window { hwnd: 42 }),
                max_duration_secs: 5,
                codec: None,
                preset: None,
                fps: None,
                with_audio: None,
                with_cursor: None,
                output: None,
            }
        );

        let primary: Request =
            serde_json::from_str(r#"{"cmd":"start","target":null,"max_duration_secs":5}"#)
                .unwrap();
        assert_eq!(
            primary,
            Request::Start {
                target: None,
                max_duration_secs: 5,
                codec: None,
                preset: None,
                fps: None,
                with_audio: None,
                with_cursor: None,
                output: None,
            }
        );
    }

    #[test]
    fn start_request_wire_format_carries_overrides_and_output() {
        let request: Request = serde_json::from_str(
            r#"{"cmd":"start","target":null,"max_duration_secs":3,"codec":"lossless","preset":"high","fps":30,"with_audio":false,"with_cursor":true,"output":"C:\\Rec\\demo.mkv"}"#,
        )
        .unwrap();
        assert_eq!(
            request,
            Request::Start {
                target: None,
                max_duration_secs: 3,
                codec: Some(Codec::Lossless),
                preset: Some(Preset::High),
                fps: Some(30),
                with_audio: Some(false),
                with_cursor: Some(true),
                output: Some(PathBuf::from(r"C:\Rec\demo.mkv")),
            }
        );

        let round_trip: Request =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(round_trip, request);
    }

    #[test]
    fn commands_without_arguments_use_snake_case_names() {
        for (line, expected) in [
            (r#"{"cmd":"stop"}"#, Request::Stop),
            (r#"{"cmd":"status"}"#, Request::Status),
            (r#"{"cmd":"list_monitors"}"#, Request::ListMonitors),
            (r#"{"cmd":"list_windows"}"#, Request::ListWindows),
        ] {
            assert_eq!(serde_json::from_str::<Request>(line).unwrap(), expected);
        }
    }

    #[test]
    fn show_request_wire_format_is_the_command_name_only() {
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"cmd":"show"}"#).unwrap(),
            Request::Show
        );
        assert_eq!(
            serde_json::to_string(&Request::Show).unwrap(),
            r#"{"cmd":"show"}"#
        );
    }

    #[test]
    fn pipe_name_is_the_prefix_followed_by_the_current_user_sid() {
        let user = UserSid::current().unwrap();
        let name = pipe_name(&user);
        assert!(
            name.starts_with(r"\\.\pipe\pxlspool-S-1-"),
            "Pipe name is not in the expected format: {name}"
        );
        let sid = &name[PIPE_NAME_PREFIX.len()..];
        assert_eq!(sid, user.text());
        assert!(sid
            .chars()
            .all(|character| character.is_ascii_digit() || character == '-' || character == 'S'));
        // For the same user, both binaries compute the same name.
        assert_eq!(pipe_name(&UserSid::current().unwrap()), name);
    }

    #[test]
    fn sid_comparison_tells_different_sids_apart() {
        let system = UserSid::parse("S-1-5-18").unwrap();
        let everyone = UserSid::parse("S-1-1-0").unwrap();
        let system_again = UserSid::parse("S-1-5-18").unwrap();
        assert_eq!(system.text(), "S-1-5-18");
        // SAFETY: Every SID is a valid SID held by a UserSid.
        unsafe {
            assert!(!system.equals(everyone.as_psid()));
            assert!(!everyone.equals(system.as_psid()));
            assert!(system.equals(system_again.as_psid()));
        }

        let user = UserSid::current().unwrap();
        let user_again = UserSid::parse(user.text()).unwrap();
        // SAFETY: Both are valid SIDs held by a UserSid.
        unsafe {
            assert!(user.equals(user_again.as_psid()));
            assert!(!user.equals(everyone.as_psid()));
        }
    }

    #[test]
    fn capture_target_keeps_the_shape_the_frontend_sends() {
        let monitor: CaptureTarget =
            serde_json::from_str(r#"{"kind":"monitor","monitor_index":1}"#).unwrap();
        assert_eq!(monitor, CaptureTarget::Monitor { monitor_index: 1 });

        let line = r#"{"kind":"region","monitor_index":1,"x":100,"y":50,"width":640,"height":360}"#;
        let region: CaptureTarget = serde_json::from_str(line).unwrap();
        assert_eq!(
            region,
            CaptureTarget::Region {
                monitor_index: 1,
                x: 100,
                y: 50,
                width: 640,
                height: 360,
            }
        );
        assert_eq!(serde_json::to_string(&region).unwrap(), line);
    }
}
