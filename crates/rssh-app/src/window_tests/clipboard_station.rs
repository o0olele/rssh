use std::{
    io,
    mem::size_of,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{GENERIC_ALL, HANDLE},
    System::{
        DataExchange::{
            CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardOwner, OpenClipboard,
        },
        StationsAndDesktops::{
            CloseWindowStation, CreateWindowStationW, GetProcessWindowStation,
            GetUserObjectInformationW, HWINSTA, SetProcessWindowStation, UOI_FLAGS, UOI_NAME,
            USEROBJECTFLAGS,
        },
    },
    UI::WindowsAndMessaging::WSF_VISIBLE,
};

pub(super) fn with_clipboard(test: impl FnOnce()) {
    let mut station = ClipboardStation::enter();
    station.assert_empty();
    station.clear_on_drop = true;
    test();
}

struct ClipboardStation {
    original: HWINSTA,
    isolated: HWINSTA,
    clear_on_drop: bool,
}

impl ClipboardStation {
    fn enter() -> Self {
        // SAFETY: All Win32 calls run in the single-test child, and every pointer
        // passed to Win32 is null or backed by a live buffer of the stated size.
        // The existing GPUI window remains attached to its original thread
        // desktop. Win32 clipboard access follows the process window station.
        unsafe {
            let original = GetProcessWindowStation();
            check(!original.is_null(), "get original window station");
            // A null name selects the logon session's noninteractive station.
            let isolated = CreateWindowStationW(null(), 0, GENERIC_ALL, null());
            check(!isolated.is_null(), "open test window station");
            let name = object_name(isolated);
            let mut flags = USEROBJECTFLAGS::default();
            check(
                GetUserObjectInformationW(
                    isolated,
                    UOI_FLAGS,
                    (&mut flags as *mut USEROBJECTFLAGS).cast(),
                    size_of::<USEROBJECTFLAGS>() as u32,
                    null_mut(),
                ) != 0,
                "read test window station flags",
            );
            assert!(
                flags.dwFlags & WSF_VISIBLE as u32 == 0
                    && !name.eq_ignore_ascii_case(&object_name(original)),
                "clipboard test requires a noninteractive window station",
            );
            check(
                SetProcessWindowStation(isolated) != 0,
                "enter test window station",
            );
            let station = Self {
                original,
                isolated,
                clear_on_drop: false,
            };
            assert_eq!(object_name(GetProcessWindowStation()), name);
            station
        }
    }

    fn assert_empty(&self) {
        // SAFETY: The single-test child switched to the isolated window station.
        unsafe {
            check(OpenClipboard(null_mut()) != 0, "open isolated clipboard");
            let empty = CountClipboardFormats() == 0 && GetClipboardOwner().is_null();
            CloseClipboard();
            assert!(empty, "the noninteractive clipboard is already in use");
        }
    }
}

impl Drop for ClipboardStation {
    fn drop(&mut self) {
        // SAFETY: The child holds both station handles, and it verified the
        // isolated clipboard was empty before enabling cleanup.
        unsafe {
            if self.clear_on_drop && OpenClipboard(null_mut()) != 0 {
                EmptyClipboard();
                CloseClipboard();
            }
            SetProcessWindowStation(self.original);
            CloseWindowStation(self.isolated);
        }
    }
}

fn object_name(handle: HANDLE) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: The buffer is mutable, and the length matches its size in bytes.
    let read = unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            buffer.as_mut_ptr().cast(),
            size_of::<[u16; 256]>() as u32,
            null_mut(),
        )
    };
    check(read != 0, "read window station name");
    let end = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

#[track_caller]
fn check(success: bool, operation: &str) {
    assert!(success, "{operation}: {}", io::Error::last_os_error());
}
