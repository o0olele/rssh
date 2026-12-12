use std::collections::BTreeMap;

use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, Packet, SftpHandle, SftpString,
    Status, StatusCode, Version,
};
use tokio::io::AsyncRead;

use super::*;

pub(super) const NOTES: &str = "first\n你好\nthird\nlast";
pub(super) const MODIFIED_AT: u32 = 1_700_000_000;

#[derive(Clone)]
pub(super) enum SftpBehavior {
    Enabled,
    EnabledWithControl(Sender<server::Handle>),
    FinalFrame(FinalSftpFrame),
    Reject,
    FloodDuringHandshake,
}

#[derive(Clone, Copy)]
pub(super) enum FinalSftpFrame {
    Complete,
    Fragmented,
    Truncated,
}

pub(super) fn exec_request(
    channel: ChannelId,
    command: &[u8],
    session: &mut server::Session,
) -> Result<(), russh::Error> {
    if command == b"reject" {
        return session.channel_failure(channel);
    }
    if command == b"hold-confirmation" {
        return Ok(());
    }

    session.channel_success(channel)?;
    match command {
        b"echo private-command" => {
            session.data(
                channel,
                Bytes::from_static(
                    b"exec request failed, try username/server/account as login name.",
                ),
            )?;
            session.exit_status_request(channel, 105)?;
        }
        b"limits" => {
            session.data(channel, Bytes::from_static(b"abc"))?;
            session.extended_data(channel, 1, Bytes::from_static(b"xy"))?;
            session.extended_data(channel, 2, Bytes::from_static(b"ignored"))?;
            session.data(channel, Bytes::from_static(b"def"))?;
            session.extended_data(channel, 1, Bytes::from_static(b"z"))?;
            session.exit_status_request(channel, 42)?;
        }
        b"signal" => {
            session.exit_signal_request(channel, russh::Sig::TERM, true, "terminated", "en")?;
        }
        b"server-close" => {
            session.data(channel, Bytes::from_static(b"partial"))?;
            return session.close(channel);
        }
        b"utf8" => {
            let text = "你好".as_bytes();
            session.data(channel, Bytes::copy_from_slice(&text[..2]))?;
            session.data(channel, Bytes::copy_from_slice(&text[2..]))?;
            session.extended_data(channel, 1, Bytes::from_static(b"!"))?;
            session.exit_status_request(channel, 0)?;
        }
        b"hang" => {
            session.data(channel, Bytes::from_static(b"started"))?;
            session.extended_data(channel, 1, Bytes::from_static(b"warning"))?;
            return Ok(());
        }
        b"flood" => {
            // Exceed the russh queue and the PTY staging capacity without
            // exceeding the SSH window. Leave the command running afterward.
            for _ in 0..4_096 {
                session.data(channel, Bytes::from_static(&[b'x'; 256]))?;
            }
            session.extended_data(channel, 1, Bytes::from_static(b"done producing"))?;
            return Ok(());
        }
        command => panic!(
            "unexpected exec command: {}",
            String::from_utf8_lossy(command)
        ),
    }
    // Leave these channels open after sending EOF and an exit notification
    // so the handler can observe the client initiating its own close.
    session.eof(channel)
}

pub(super) async fn subsystem_request(
    channel: Channel<server::Msg>,
    name: &str,
    session: &mut server::Session,
    probe: MultiplexProbe,
) -> Result<(), russh::Error> {
    let id = channel.id();
    if name != "sftp" {
        return session.channel_failure(id);
    }
    match &probe.sftp {
        Some(SftpBehavior::Enabled | SftpBehavior::EnabledWithControl(_)) => {
            session.channel_success(id)?;
            if let Some(SftpBehavior::EnabledWithControl(handles)) = &probe.sftp {
                handles.try_send(session.handle()).unwrap();
            }
            russh_sftp::server::run(channel.into_stream(), TestFs::new(probe)).await;
        }
        Some(SftpBehavior::FinalFrame(frame)) => {
            session.channel_success(id)?;
            tokio::spawn(final_sftp_frame(channel, session.handle(), *frame));
        }
        Some(SftpBehavior::FloodDuringHandshake) => {
            session.channel_success(id)?;
            // An invalid SFTP packet length followed by enough SSH packets to
            // fill the channel inbox after the SFTP client abandons the stream.
            for _ in 0..4_096 {
                session.data(id, Bytes::from_static(&[0xff; 256]))?;
            }
        }
        Some(SftpBehavior::Reject) | None => session.channel_failure(id)?,
    }
    Ok(())
}

async fn read_sftp_packet(stream: &mut (impl AsyncRead + Unpin)) -> Option<Packet> {
    let length = match stream.read_u32().await {
        Ok(length) => length,
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return None,
        Err(error) => panic!("SFTP length read failed: {error}"),
    };
    let mut packet = vec![0; length as usize];
    stream.read_exact(&mut packet).await.unwrap();
    Some(Packet::try_from(&mut Bytes::from(packet)).unwrap())
}

async fn final_sftp_frame(
    mut channel: Channel<server::Msg>,
    remote: server::Handle,
    frame: FinalSftpFrame,
) {
    let id = channel.id();
    // ChannelStream sends CLOSE on drop. Use a reader so this fixture ends
    // its write stream with EOF and lets the client initiate CLOSE.
    let mut reader = channel.make_reader();
    assert!(matches!(
        read_sftp_packet(&mut reader).await,
        Some(Packet::Init(_))
    ));
    let version = Bytes::try_from(Packet::Version(Version::default())).unwrap();
    remote.data(id, version).await.unwrap();
    while let Some(packet) = read_sftp_packet(&mut reader).await {
        let Packet::Lstat(request) = packet else {
            panic!("expected SFTP LSTAT");
        };
        let response = Attrs {
            id: request.id,
            attrs: Entry::Dir.attrs(),
        };
        let mut packet = Bytes::try_from(Packet::Attrs(response)).unwrap();
        match request.path.as_str() {
            "/existing" => remote.data(id, packet).await.unwrap(),
            "/final" => {
                // Send every fragment and EOF through the same SSH message
                // queue. The first fragment splits the SFTP length header.
                match frame {
                    FinalSftpFrame::Complete => remote.data(id, packet).await.unwrap(),
                    FinalSftpFrame::Fragmented => {
                        remote.data(id, packet.split_to(2)).await.unwrap();
                        remote.data(id, packet).await.unwrap();
                    }
                    FinalSftpFrame::Truncated => {
                        let incomplete = packet.slice(..packet.len() - 1);
                        remote.data(id, incomplete).await.unwrap();
                    }
                }
                remote.eof(id).await.unwrap();
                return;
            }
            path => panic!("unexpected SFTP path: {path:?}"),
        }
    }
}

enum Entry {
    File(Vec<u8>),
    Dir,
    Symlink,
    Other,
}

impl Entry {
    fn attrs(&self) -> FileAttributes {
        let (mode, size) = match self {
            Self::File(data) => (0o100644, Some(data.len() as u64)),
            Self::Dir => (0o040755, None),
            Self::Symlink => (0o120777, None),
            Self::Other => (0o010644, None),
        };
        FileAttributes {
            size,
            permissions: Some(mode),
            mtime: Some(MODIFIED_AT),
            ..Default::default()
        }
    }
}

struct TestFs {
    entries: BTreeMap<String, Entry>,
    dir_offsets: HashMap<String, usize>,
    probe: MultiplexProbe,
}

impl TestFs {
    fn new(probe: MultiplexProbe) -> Self {
        let entries = [
            ("/", Entry::Dir),
            ("/existing", Entry::Dir),
            ("/invalid.txt", Entry::File(vec![0xff])),
            ("/link", Entry::Symlink),
            ("/notes.txt", Entry::File(NOTES.as_bytes().to_vec())),
            ("/pipe", Entry::Other),
        ];
        Self {
            entries: entries
                .into_iter()
                .map(|(name, entry)| (name.to_owned(), entry))
                .collect(),
            dir_offsets: HashMap::new(),
            probe,
        }
    }

    fn require_dir(&self, path: &str) -> Result<(), StatusCode> {
        match self.entries.get(path) {
            Some(Entry::Dir) => Ok(()),
            _ => Err(StatusCode::NoSuchFile),
        }
    }

    async fn attributes(&self, id: u32, path: &str) -> Result<Attrs, StatusCode> {
        if path == "/stall" {
            let (release, proceed) = oneshot::channel();
            self.probe.record(ServerEvent::SftpRequestWaiting(release));
            let _ = proceed.await;
        }
        let entry = self.entries.get(path).ok_or(StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: entry.attrs(),
        })
    }
}

fn parent(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((directory, _)) if !directory.is_empty() => directory,
        _ => "/",
    }
}

fn as_path(bytes: &[u8]) -> Result<&str, StatusCode> {
    std::str::from_utf8(bytes).map_err(|_| StatusCode::Failure)
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

impl russh_sftp::server::Handler for TestFs {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn open(
        &mut self,
        id: u32,
        path: SftpString,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let name = as_path(path.as_ref())?;
        self.require_dir(parent(name))?;
        if matches!(name, "/close-denied.txt" | "/read-and-close-denied.txt") {
            return Ok(Handle {
                id,
                handle: path.into(),
            });
        }
        if flags.contains(OpenFlags::CREATE) {
            self.entries
                .entry(name.to_owned())
                .or_insert_with(|| Entry::File(Vec::new()));
        }
        let Some(Entry::File(data)) = self.entries.get_mut(name) else {
            return Err(StatusCode::NoSuchFile);
        };
        if flags.contains(OpenFlags::TRUNCATE) {
            data.clear();
        }
        Ok(Handle {
            id,
            handle: path.into(),
        })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        let path = as_path(handle.as_bytes())?;
        if matches!(path, "/close-denied.txt" | "/read-and-close-denied.txt") {
            return Err(StatusCode::PermissionDenied);
        }
        self.dir_offsets.remove(path);
        Ok(ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let path = match as_path(handle.as_bytes())? {
            "/close-denied.txt" => "/notes.txt",
            "/read-and-close-denied.txt" => return Err(StatusCode::NoSuchFile),
            path => path,
        };
        let Some(Entry::File(data)) = self.entries.get(path) else {
            return Err(StatusCode::NoSuchFile);
        };
        let offset = usize::try_from(offset).map_err(|_| StatusCode::Eof)?;
        if offset >= data.len() {
            return Err(StatusCode::Eof);
        }
        let end = data.len().min(offset.saturating_add(len as usize));
        Ok(Data {
            id,
            data: data[offset..end].to_vec(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        new_data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let path = as_path(handle.as_bytes())?;
        let Some(Entry::File(data)) = self.entries.get_mut(path) else {
            return Err(StatusCode::NoSuchFile);
        };
        let offset = usize::try_from(offset).map_err(|_| StatusCode::Failure)?;
        let end = offset
            .checked_add(new_data.len())
            .ok_or(StatusCode::Failure)?;
        data.resize(end.max(data.len()), 0);
        data[offset..end].copy_from_slice(&new_data);
        Ok(ok(id))
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        self.attributes(id, as_path(path.as_ref())?).await
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        self.attributes(id, as_path(path.as_ref())?).await
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        self.attributes(id, as_path(handle.as_bytes())?).await
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let path = as_path(path.as_ref())?;
        self.require_dir(parent(path))?;
        if self.entries.contains_key(path) {
            return Err(StatusCode::Failure);
        }
        self.entries.insert(path.to_owned(), Entry::Dir);
        Ok(ok(id))
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let name = as_path(path.as_ref())?;
        self.require_dir(name)?;
        self.dir_offsets.insert(name.to_owned(), 0);
        Ok(Handle {
            id,
            handle: path.into(),
        })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let path = as_path(handle.as_bytes())?;
        let offset = self.dir_offsets.get_mut(path).ok_or(StatusCode::Failure)?;
        let (name, entry) = self
            .entries
            .iter()
            .filter(|(name, _)| name.as_str() != path && parent(name) == path)
            .nth(*offset)
            .ok_or(StatusCode::Eof)?;
        *offset += 1;
        let name = name.rsplit('/').next().expect("test paths are absolute");
        Ok(Name {
            id,
            files: vec![File::new(name, entry.attrs())],
        })
    }
}
