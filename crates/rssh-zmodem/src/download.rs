use std::{
    fs::Metadata,
    io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncReadExt, AsyncWriteExt},
};

use crate::{ConflictAction, ConflictInfo, TransferDirection};

// Leave room for the staging and rename suffixes on filesystems that cap a
// component at 255 bytes. Applying the limit at a character boundary also
// bounds the UTF-16 component length on Windows.
const MAX_FILENAME_BYTES: usize = 220;
const PART_SUFFIX: &str = ".rssh-part";

/// Converts an untrusted peer's filename into a portable, single path component.
pub fn sanitize_filename(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = match name.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &name[2..],
        _ => name,
    };
    let mut safe = String::new();
    for ch in name.chars() {
        if safe.len() + ch.len_utf8() > MAX_FILENAME_BYTES {
            break;
        }
        safe.push(
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            },
        );
    }
    safe.truncate(safe.trim_end_matches([' ', '.']).len());
    if safe.is_empty() {
        return "download".into();
    }

    let device = safe
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let device = device.to_ascii_uppercase();
    let numbered_device = device
        .strip_prefix("COM")
        .or_else(|| device.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if numbered_device
        || matches!(
            device.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        )
    {
        let prefix_limit = safe.floor_char_boundary(MAX_FILENAME_BYTES - 1);
        safe.truncate(safe[..prefix_limit].trim_end_matches([' ', '.']).len());
        safe.insert(0, '_');
    }
    safe
}

pub(crate) struct DownloadOffer {
    destination: PathBuf,
    file_name: String,
    remote_size: Option<u64>,
    remote_modified: Option<DateTime<Utc>>,
    existing: Option<ExistingFile>,
    destination_exists: bool,
}

struct ExistingFile {
    path: PathBuf,
    metadata: Metadata,
}

impl DownloadOffer {
    pub(crate) async fn inspect(
        directory: &Path,
        file_name: &str,
        remote_size: Option<u64>,
        remote_modified: Option<DateTime<Utc>>,
    ) -> io::Result<Self> {
        let file_name = sanitize_filename(file_name);
        let directory = fs::canonicalize(directory).await?;
        let destination = directory.join(&file_name);
        let target = regular_metadata(&destination)
            .await?
            .map(|metadata| ExistingFile {
                path: destination.clone(),
                metadata,
            });
        let destination_exists = target.is_some();
        let partial = find_partial(&directory, &destination, remote_size).await?;
        // A staged attempt can have progressed past an older file. Surface
        // the actual resume source in the conflict dialog in that case.
        let existing = match (target, partial) {
            (Some(target), Some(partial))
                if resumable(partial.metadata.len(), remote_size)
                    && partial.metadata.modified().ok() > target.metadata.modified().ok()
                    && (!resumable(target.metadata.len(), remote_size)
                        || partial.metadata.len() > target.metadata.len()) =>
            {
                Some(partial)
            }
            (target, partial) => target.or(partial),
        };
        Ok(Self {
            destination,
            file_name,
            remote_size,
            remote_modified,
            existing,
            destination_exists,
        })
    }

    pub(crate) fn conflict(&self) -> Option<ConflictInfo> {
        let existing = self.existing.as_ref()?;
        Some(ConflictInfo {
            file_name: self.file_name.clone(),
            local_path: existing.path.clone(),
            local_size: existing.metadata.len(),
            local_modified: existing.metadata.modified().ok().map(DateTime::<Utc>::from),
            remote_size: self.remote_size,
            remote_modified: self.remote_modified,
            direction: TransferDirection::Download,
        })
    }

    pub(crate) async fn open(
        self,
        action: Option<ConflictAction>,
    ) -> io::Result<Option<DownloadFile>> {
        let policy = match action {
            Some(ConflictAction::Skip) => return Ok(None),
            Some(ConflictAction::Rename) => CommitPolicy::Rename,
            Some(ConflictAction::Overwrite | ConflictAction::Resume) if self.destination_exists => {
                CommitPolicy::Replace
            }
            _ => CommitPolicy::Create,
        };

        let (resume, resumed_partial) = if action == Some(ConflictAction::Resume) {
            let existing = self
                .existing
                .ok_or_else(|| invalid_resume(&self.destination))?;
            let source = open_resume_source(&existing.path).await?;
            let metadata = source.metadata().await?;
            let len = metadata.len();
            if !resumable(len, self.remote_size)
                || !same_resume_source(&existing.metadata, &metadata)
            {
                return Err(invalid_resume(&existing.path));
            }
            let resumed_partial = (existing.path != self.destination).then_some(existing);
            (Some((source, len as u32)), resumed_partial)
        } else {
            (None, None)
        };

        let (staging, mut file) = create_staging(&self.destination).await?;
        let offset = match resume {
            Some((source, offset)) => {
                let copied =
                    tokio::io::copy(&mut source.take(u64::from(offset)), &mut file).await?;
                if copied != u64::from(offset) {
                    return Err(invalid_resume(&self.destination));
                }
                offset
            }
            None => 0,
        };
        Ok(Some(DownloadFile {
            destination: self.destination,
            staging,
            file,
            offset,
            written: u64::from(offset),
            expected: self.remote_size,
            policy,
            resumed_partial,
        }))
    }
}

enum CommitPolicy {
    Create,
    Replace,
    Rename,
}

pub(crate) struct DownloadFile {
    destination: PathBuf,
    staging: PathBuf,
    file: File,
    offset: u32,
    written: u64,
    expected: Option<u64>,
    policy: CommitPolicy,
    resumed_partial: Option<ExistingFile>,
}

impl DownloadFile {
    pub(crate) fn offset(&self) -> u32 {
        self.offset
    }

    pub(crate) async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let written = self.written.saturating_add(bytes.len() as u64);
        if written > u64::from(u32::MAX) || self.expected.is_some_and(|expected| written > expected)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ZMODEM file exceeds its advertised size or the 4 GiB − 1 protocol limit",
            ));
        }
        self.file.write_all(bytes).await?;
        self.written = written;
        Ok(())
    }

    pub(crate) async fn preserve(&mut self) -> io::Result<()> {
        self.file.flush().await
    }

    pub(crate) async fn commit(mut self) -> io::Result<PathBuf> {
        if let Some(expected) = self.expected.filter(|&expected| self.written != expected) {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "ZMODEM file ended after {} bytes, expected {expected}",
                    self.written
                ),
            ));
        }
        self.preserve().await?;
        self.file.sync_data().await?;
        drop(self.file);
        regular_metadata(&self.staging).await?;
        match self.policy {
            CommitPolicy::Create => move_noclobber(&self.staging, &self.destination).await?,
            CommitPolicy::Replace => {
                regular_metadata(&self.destination).await?;
                fs::rename(&self.staging, &self.destination).await?;
            }
            CommitPolicy::Rename => {
                let mut next = 1;
                loop {
                    let (destination, index) = find_rename(&self.destination, next).await?;
                    match move_noclobber(&self.staging, &destination).await {
                        Ok(()) => return Ok(destination),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            next = next_index(index)?;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        if let Some(partial) = self.resumed_partial {
            remove_resumed_partial(partial).await;
        }
        Ok(self.destination)
    }
}

async fn remove_resumed_partial(partial: ExistingFile) {
    let result = async {
        if regular_metadata(&partial.path)
            .await?
            .is_some_and(|current| same_resume_source(&partial.metadata, &current))
        {
            fs::remove_file(&partial.path).await?;
        }
        Ok::<_, io::Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(path = %partial.path.display(), %error, "could not remove resumed staging file");
    }
}

fn resumable(len: u64, remote_size: Option<u64>) -> bool {
    len <= u64::from(u32::MAX) && remote_size.is_some_and(|size| len < size)
}

fn invalid_resume(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "cannot resume {} without an unchanged local file smaller than the advertised size",
            path.display()
        ),
    )
}

fn is_regular(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_file()
}

fn same_resume_source(expected: &Metadata, actual: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if expected.dev() != actual.dev() || expected.ino() != actual.ino() {
            return false;
        }
    }
    expected.len() == actual.len() && expected.modified().ok() == actual.modified().ok()
}

async fn regular_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) if is_regular(&metadata) => Ok(Some(metadata)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "ZMODEM destination {} must be a regular file",
                path.display()
            ),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

async fn open_resume_source(path: &Path) -> io::Result<File> {
    regular_metadata(path)
        .await?
        .ok_or_else(|| invalid_resume(path))?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_SHARE_READ: u32 = 1;
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    let file = options.open(path).await?;
    if !is_regular(&file.metadata().await?) {
        return Err(invalid_resume(path));
    }
    Ok(file)
}

fn staging_basename(destination: &Path) -> String {
    let name = destination
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    format!(".{name}{PART_SUFFIX}")
}

fn staging_path(destination: &Path, basename: &str, index: u32) -> PathBuf {
    if index == 0 {
        destination.with_file_name(basename)
    } else {
        destination.with_file_name(format!("{basename}.{index}"))
    }
}

fn staging_index(entry_name: &str, basename: &str) -> Option<u32> {
    fn matches(name: &str, expected: &str) -> bool {
        name == expected || (cfg!(windows) && name.to_uppercase() == expected.to_uppercase())
    }

    if matches(entry_name, basename) {
        return Some(0);
    }
    let (name, index) = entry_name.rsplit_once('.')?;
    if matches(name, basename) {
        index.parse::<u32>().ok().filter(|&index| index != 0)
    } else {
        None
    }
}

async fn find_partial(
    directory: &Path,
    destination: &Path,
    remote_size: Option<u64>,
) -> io::Result<Option<ExistingFile>> {
    let basename = staging_basename(destination);
    let mut entries = fs::read_dir(directory).await?;
    let mut best = None;
    while let Some(entry) = entries.next_entry().await? {
        let entry_name = entry.file_name();
        let Some(entry_name) = entry_name.to_str() else {
            continue;
        };
        let Some(index) = staging_index(entry_name, &basename) else {
            continue;
        };
        // The lookup uses the offered spelling so filesystem case rules also
        // apply inside Windows directories configured to be case-sensitive.
        let path = staging_path(destination, &basename, index);
        let metadata = match regular_metadata(&path).await {
            Ok(Some(metadata)) => metadata,
            Ok(None) => continue,
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => continue,
            Err(error) => return Err(error),
        };
        let len = metadata.len();
        if best.as_ref().is_none_or(|existing: &ExistingFile| {
            resumable(len, remote_size)
                && (!resumable(existing.metadata.len(), remote_size)
                    || len > existing.metadata.len())
        }) {
            best = Some(ExistingFile { path, metadata });
        }
    }
    Ok(best)
}

async fn create_staging(destination: &Path) -> io::Result<(PathBuf, File)> {
    let basename = staging_basename(destination);
    for index in 0..=u32::MAX {
        let path = staging_path(destination, &basename, index);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(
        "no unused ZMODEM staging filename available",
    ))
}

async fn find_rename(destination: &Path, mut index: u32) -> io::Result<(PathBuf, u32)> {
    let stem = destination
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let extension = destination.extension().map(|ext| ext.to_string_lossy());
    loop {
        let mut name = format!("{stem} ({index})");
        if let Some(extension) = &extension {
            name.push('.');
            name.push_str(extension);
        }
        let candidate = destination.with_file_name(name);
        match fs::symlink_metadata(&candidate).await {
            Ok(_) => index = next_index(index)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((candidate, index)),
            Err(error) => return Err(error),
        }
    }
}

fn next_index(index: u32) -> io::Result<u32> {
    index
        .checked_add(1)
        .ok_or_else(|| io::Error::other("no unused ZMODEM filename available"))
}

#[cfg(windows)]
async fn move_noclobber(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileW(existing: *const u16, new: *const u16) -> i32;
    }

    let source: Vec<_> = source.as_os_str().encode_wide().chain([0]).collect();
    let destination: Vec<_> = destination.as_os_str().encode_wide().chain([0]).collect();
    tokio::task::spawn_blocking(move || {
        // SAFETY: Both paths are NUL-terminated and live through the call.
        if unsafe { MoveFileW(source.as_ptr(), destination.as_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
    .await?
}

#[cfg(not(windows))]
async fn move_noclobber(source: &Path, destination: &Path) -> io::Result<()> {
    fs::hard_link(source, destination).await?;
    if let Err(error) = fs::remove_file(source).await {
        tracing::warn!(path = %source.display(), %error, "completed download still has a staging link");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_untrusted_path_components() {
        for (input, expected) in [
            ("../../evil.txt", "evil.txt"),
            (r"C:\Windows\foo", "foo"),
            ("C:relative.txt", "relative.txt"),
            ("report<>\"|?*:\u{0008}.txt", "report________.txt"),
            ("CON.txt", "_CON.txt"),
            ("NUL", "_NUL"),
            ("COM¹.txt", "_COM¹.txt"),
            ("lpt9 .txt", "_lpt9 .txt"),
            ("note.  ", "note"),
            ("..", "download"),
        ] {
            assert_eq!(sanitize_filename(input), expected, "input {input:?}");
        }
        assert!(sanitize_filename(&"文".repeat(255)).len() <= MAX_FILENAME_BYTES);
        let name = sanitize_filename(&format!("CON.{}", "long".repeat(90)));
        assert_eq!(sanitize_filename(&name), name);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn finds_numbered_part_under_case_insensitive_spelling() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join(".Report.TXT.rssh-part.2"), b"abc").await?;
        let offer = DownloadOffer::inspect(directory.path(), "report.txt", Some(6), None).await?;
        assert_eq!(offer.conflict().unwrap().local_size, 3);
        Ok(())
    }

    #[tokio::test]
    async fn overwrite_commits_after_complete_file_and_keeps_partial_on_drop() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("report.txt");
        fs::write(&path, b"original").await?;
        std::fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(std::time::UNIX_EPOCH)?;
        let offer = DownloadOffer::inspect(directory.path(), "report.txt", Some(8), None).await?;
        let mut file = offer.open(Some(ConflictAction::Overwrite)).await?.unwrap();
        file.write_all(b"new").await?;
        file.preserve().await?;
        drop(file);
        assert_eq!(fs::read(&path).await?, b"original");

        let offer = DownloadOffer::inspect(directory.path(), "report.txt", Some(8), None).await?;
        assert_eq!(offer.conflict().unwrap().local_size, 3);
        let mut file = offer.open(Some(ConflictAction::Resume)).await?.unwrap();
        assert_eq!(file.offset(), 3);
        file.write_all(b" data").await?;
        let saved = file.commit().await?;
        assert_eq!(fs::read(&saved).await?, b"new data");
        assert!(!fs::try_exists(directory.path().join(".report.txt.rssh-part")).await?);
        let offer = DownloadOffer::inspect(directory.path(), "report.txt", Some(8), None).await?;
        assert_eq!(offer.conflict().unwrap().local_path, saved);
        Ok(())
    }

    #[tokio::test]
    async fn resume_leaves_a_staging_source_that_changed_while_transferring() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let stage = directory.path().join(".file.txt.rssh-part");
        fs::write(&stage, b"new").await?;
        let offer = DownloadOffer::inspect(directory.path(), "file.txt", Some(8), None).await?;
        let mut file = offer.open(Some(ConflictAction::Resume)).await?.unwrap();
        fs::write(&stage, b"changed").await?;
        file.write_all(b" data").await?;
        assert_eq!(fs::read(file.commit().await?).await?, b"new data");
        assert_eq!(fs::read(stage).await?, b"changed");
        Ok(())
    }

    #[tokio::test]
    async fn rename_handles_a_late_destination_collision() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("file.txt"), b"original").await?;
        let offer = DownloadOffer::inspect(directory.path(), "file.txt", Some(3), None).await?;
        let mut file = offer.open(Some(ConflictAction::Rename)).await?.unwrap();
        file.write_all(b"new").await?;
        let collision = directory.path().join("file (1).txt");
        fs::write(&collision, b"concurrent").await?;
        let saved = file.commit().await?;
        assert_eq!(saved.file_name().unwrap(), "file (2).txt");
        assert_eq!(fs::read(saved).await?, b"new");
        assert_eq!(fs::read(collision).await?, b"concurrent");
        Ok(())
    }

    #[tokio::test]
    async fn late_collision_leaves_existing_file_and_partial_in_place() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("file.txt");
        let offer = DownloadOffer::inspect(directory.path(), "file.txt", Some(3), None).await?;
        let mut file = offer.open(None).await?.unwrap();
        file.write_all(b"new").await?;
        fs::write(&path, b"concurrent").await?;
        assert_eq!(
            file.commit().await.unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(path).await?, b"concurrent");
        assert_eq!(
            fs::read(directory.path().join(".file.txt.rssh-part")).await?,
            b"new"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_destination_symlinks() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let external = tempfile::NamedTempFile::new()?;
        std::os::unix::fs::symlink(external.path(), directory.path().join("file.txt"))?;
        assert!(
            DownloadOffer::inspect(directory.path(), "file.txt", Some(3), None)
                .await
                .is_err()
        );
        assert_eq!(external.as_file().metadata()?.len(), 0);
        Ok(())
    }
}
