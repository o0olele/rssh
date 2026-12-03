use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::ptr::{from_ref, null};
use std::time::Duration;

use tokio::process::{Child, Command};
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
};

pub(super) struct Job(OwnedHandle);

impl Job {
    pub(super) fn prepare(command: &mut Command) -> io::Result<Self> {
        // SAFETY: Null attributes and name create a private, noninheritable Job Object.
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateJobObjectW returned a new, valid handle with no other owner.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: The Job Object is live and the buffer type and length match the info class.
        if unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        Ok(job)
    }

    pub(super) fn attach_and_resume(&self, child: &Child) -> io::Result<()> {
        let handle = child.raw_handle().expect("new Agent process handle");
        // SAFETY: Both the Job Object and process handles remain live for the call.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), handle) } == 0 {
            return Err(io::Error::last_os_error());
        }

        // The standard process wrapper owns the original thread handle internally. The
        // new process is suspended and has a single thread until we resume it here.
        let thread = suspended_thread(child.id().expect("new Agent process ID"))?;
        // SAFETY: The owned thread handle has THREAD_SUSPEND_RESUME access.
        match unsafe { ResumeThread(thread.as_raw_handle()) } {
            1 => Ok(()),
            u32::MAX => Err(io::Error::last_os_error()),
            _ => Err(io::Error::other("unexpected Agent thread suspend count")),
        }
    }
}

fn suspended_thread(pid: u32) -> io::Result<OwnedHandle> {
    // SAFETY: TH32CS_SNAPTHREAD requests a system thread snapshot and ignores the PID argument.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateToolhelp32Snapshot returned a new handle.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..THREADENTRY32::default()
    };
    // SAFETY: The snapshot is live and entry is a writable THREADENTRY32 of the indicated size.
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    let mut thread_id = None;
    while found != 0 {
        if entry.dwSize as usize == size_of::<THREADENTRY32>() && entry.th32OwnerProcessID == pid {
            if thread_id.replace(entry.th32ThreadID).is_some() {
                return Err(io::Error::other("suspended Agent has multiple threads"));
            }
        }
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        // SAFETY: The snapshot is live and entry is a writable THREADENTRY32 of the indicated size.
        found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    let end = io::Error::last_os_error();
    if end.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(end);
    }
    let thread_id =
        thread_id.ok_or_else(|| io::Error::other("suspended Agent thread not found"))?;
    // SAFETY: The ID came from the snapshot while our child stayed alive and suspended.
    let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
    if thread.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenThread returned a new, valid handle with no other owner.
    Ok(unsafe { OwnedHandle::from_raw_handle(thread) })
}

// A closing Job Object terminates the tree asynchronously. Give Windows time
// to release descendants' current directories and private DSH state files.
pub(super) fn try_remove_home(home: tempfile::TempDir) -> Option<PathBuf> {
    let path = home.path().to_path_buf();
    match home.close() {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Some(path),
        _ => None,
    }
}

pub(super) fn retry_remove_home(path: PathBuf) {
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(25));
        match std::fs::remove_dir_all(&path) {
            Ok(()) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(_) => {}
        }
    }
}

pub(super) fn augment_path(
    path: Option<&OsStr>,
    inherited: impl Fn(&str) -> Option<OsString>,
) -> Option<OsString> {
    let mut locations: Vec<_> = path.into_iter().flat_map(std::env::split_paths).collect();
    for (variable, subdir) in [
        ("APPDATA", "npm"),
        ("LOCALAPPDATA", "pnpm"),
        ("PNPM_HOME", ""),
        ("USERPROFILE", r".local\bin"),
        ("USERPROFILE", r".bun\bin"),
        ("BUN_INSTALL", "bin"),
        ("ProgramFiles", "nodejs"),
        ("ProgramW6432", "nodejs"),
        ("ProgramFiles(x86)", "nodejs"),
        ("LOCALAPPDATA", r"Programs\nodejs"),
    ] {
        if let Some(home) = inherited(variable) {
            let directory = PathBuf::from(home).join(subdir);
            if directory.is_absolute() && directory.is_dir() {
                locations.push(directory);
            }
        }
    }
    let mut seen = HashSet::new();
    locations.retain(|dir| {
        let key = dir
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_lowercase();
        seen.insert(key)
    });
    if locations.is_empty() {
        return path.map(OsStr::to_os_string);
    }
    std::env::join_paths(locations)
        .ok()
        .or_else(|| path.map(OsStr::to_os_string))
}

pub(super) fn executable_candidates(
    locations: Vec<PathBuf>,
    pathext: Option<&OsStr>,
) -> Vec<PathBuf> {
    if locations
        .first()
        .is_some_and(|path| path.extension().is_some())
    {
        // Rust's Command selects cmd.exe for .cmd and .bat and escapes arguments.
        return locations;
    }

    let mut shims = Vec::new();
    let configured = pathext.unwrap_or_else(|| OsStr::new("")).to_string_lossy();
    for entry in configured.split(';').chain([".CMD", ".BAT"]) {
        let extension = entry.trim().to_ascii_uppercase();
        if matches!(extension.as_str(), ".CMD" | ".BAT") && !shims.contains(&extension) {
            shims.push(extension);
        }
    }

    let mut candidates = Vec::with_capacity(locations.len() * 4);
    for extensions in [&[".EXE".into()][..], &shims, &[".COM".into()]] {
        for location in &locations {
            candidates.extend(
                extensions
                    .iter()
                    .map(|extension| location.with_extension(&extension[1..])),
            );
        }
    }
    candidates
}

#[cfg(test)]
mod tests;
