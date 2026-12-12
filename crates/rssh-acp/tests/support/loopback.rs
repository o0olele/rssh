use std::collections::{HashMap, HashSet};
use std::net::Shutdown;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rssh_ssh::{
    HostKeyDecision, ResolvedAuth, SshConnectConfig, SshEvent, SshSessionHandle, SshTransport,
    spawn_ssh_session,
};
use russh::{Channel, ChannelId, Pty, Sig, keys, server};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle as RuntimeHandle;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

pub const WAIT: Duration = Duration::from_secs(10);
pub const NOTES: &str = "first\n你好\nlast\n";
pub const GATEWAY_ERROR: &str = "exec request failed, try username/server/account as login name.";
pub const GATEWAY_STDERR: &str = "EXEC REQUEST FAILED: check the LOGIN NAME";

pub struct Loopback {
    pub port: u16,
    pub shell: SshSessionHandle,
    pub transport: SshTransport,
    pub probe: Arc<Probe>,
    socket: std::net::TcpStream,
    server: JoinHandle<()>,
    _known_hosts: tempfile::TempDir,
}

impl Loopback {
    pub async fn start() -> Self {
        let known_hosts = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut config = SshConnectConfig::new(
            "127.0.0.1",
            port,
            "tester",
            ResolvedAuth::Password("fixture password".into()),
        );
        config.known_hosts_path = Some(known_hosts.path().join("known_hosts"));
        let shell = spawn_ssh_session(&RuntimeHandle::current(), config);
        let (socket, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let socket = socket.into_std().unwrap();
        let stream = TcpStream::from_std(socket.try_clone().unwrap()).unwrap();
        let probe = Arc::new(Probe::new());
        let server_probe = probe.clone();
        let server = tokio::spawn(async move {
            let key = keys::ssh_key::private::Ed25519Keypair::from_seed(&[99; 32]);
            let config = Arc::new(server::Config {
                keys: vec![key.into()],
                auth_rejection_time: Duration::ZERO,
                ..Default::default()
            });
            let handler = SshServer {
                probe: server_probe,
                channels: HashMap::new(),
                ptys: HashSet::new(),
            };
            let session = server::run_stream(config, stream, handler).await.unwrap();
            let _ = session.await;
        });
        let transport = timeout(WAIT, async {
            loop {
                match shell.events.recv().await.unwrap() {
                    SshEvent::HostKeyChallenge(challenge) => challenge
                        .responder
                        .send(HostKeyDecision::AcceptOnce)
                        .unwrap(),
                    SshEvent::TransportReady(transport) => break transport,
                    SshEvent::Error(error) => panic!("SSH connection failed: {error}"),
                    _ => (),
                }
            }
        })
        .await
        .expect("SSH connection ready");
        Self {
            port,
            shell,
            transport,
            probe,
            socket,
            server,
            _known_hosts: known_hosts,
        }
    }

    pub fn disconnect(&self) {
        self.socket.shutdown(Shutdown::Both).unwrap();
    }

    pub async fn wait_for_disconnect(&self) {
        timeout(WAIT, async {
            while let Ok(event) = self.shell.events.recv().await {
                if matches!(event, SshEvent::Disconnected(_)) {
                    break;
                }
            }
        })
        .await
        .expect("SSH disconnected");
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        self.server.abort();
    }
}

pub struct Probe {
    pub authenticated: AtomicUsize,
    pub pty_requests: AtomicUsize,
    pub sftp_requests: AtomicUsize,
    pub commands: Mutex<Vec<(ChannelId, String)>>,
    closed: Mutex<Vec<ChannelId>>,
    files: Mutex<HashMap<String, Entry>>,
}

impl Probe {
    fn new() -> Self {
        Self {
            authenticated: AtomicUsize::new(0),
            pty_requests: AtomicUsize::new(0),
            sftp_requests: AtomicUsize::new(0),
            commands: Mutex::new(Vec::new()),
            closed: Mutex::new(Vec::new()),
            files: Mutex::new(HashMap::from([
                ("/".into(), Entry::Directory),
                ("/notes.txt".into(), Entry::Regular(NOTES.as_bytes().into())),
            ])),
        }
    }

    pub async fn wait_for_exec(&self, command: &str) -> ChannelId {
        self.wait_for(|| {
            self.commands
                .lock()
                .unwrap()
                .iter()
                .find(|(_, name)| name.contains(command))
                .map(|(channel, _)| *channel)
        })
        .await
    }

    pub async fn wait_for_close(&self, channel: ChannelId) {
        self.wait_for(|| self.closed.lock().unwrap().contains(&channel).then_some(()))
            .await;
    }

    pub fn file_content(&self, path: &str) -> Option<String> {
        match self.files.lock().unwrap().get(path)? {
            Entry::Regular(bytes) => Some(String::from_utf8(bytes.clone()).unwrap()),
            Entry::Directory => None,
        }
    }

    async fn wait_for<T>(&self, mut poll: impl FnMut() -> Option<T>) -> T {
        timeout(WAIT, async {
            loop {
                if let Some(value) = poll() {
                    return value;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("SSH fixture did not receive expected event")
    }
}

struct SshServer {
    probe: Arc<Probe>,
    channels: HashMap<ChannelId, Channel<server::Msg>>,
    ptys: HashSet<ChannelId>,
}

impl server::Handler for SshServer {
    type Error = russh::Error;

    async fn auth_password(
        &mut self,
        user: &str,
        password: &str,
    ) -> Result<server::Auth, Self::Error> {
        assert_eq!((user, password), ("tester", "fixture password"));
        Ok(server::Auth::Accept)
    }

    async fn auth_succeeded(&mut self, _: &mut server::Session) -> Result<(), Self::Error> {
        self.probe.authenticated.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _: &str,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: &[(Pty, u32)],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.probe.pty_requests.fetch_add(1, Ordering::Relaxed);
        self.channels.remove(&channel);
        self.ptys.insert(channel);
        session.channel_success(channel)
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if self.ptys.contains(&channel) {
            session.data(channel, data.to_vec())?;
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        assert!(
            self.channels.remove(&channel).is_some(),
            "exec requested a PTY"
        );
        let command = std::str::from_utf8(command).unwrap();
        self.probe
            .commands
            .lock()
            .unwrap()
            .push((channel, command.into()));
        if command.contains("hold_exec_reply") {
            return Ok(());
        }
        session.channel_success(channel)?;
        if command.contains("hold_") {
            session.data(channel, b"running".to_vec())?;
            return Ok(());
        }
        let reply = match command {
            "echo hello" => Some((105, GATEWAY_ERROR, "")),
            "other_error" => Some((105, "some other error", "")),
            "gateway_stderr" => Some((1, "", GATEWAY_STDERR)),
            "print_message" => Some((0, GATEWAY_ERROR, "")),
            _ => None,
        };
        if let Some((status, stdout, stderr)) = reply {
            if !stdout.is_empty() {
                session.data(channel, stdout.as_bytes().to_vec())?;
            }
            if !stderr.is_empty() {
                session.extended_data(channel, 1, stderr.as_bytes().to_vec())?;
            }
            session.exit_status_request(channel, status)?;
            return session.eof(channel);
        }
        if command.contains("utf8") {
            let text = "你好".as_bytes();
            session.data(channel, text[..2].to_vec())?;
            session.data(channel, text[2..].to_vec())?;
            session.extended_data(channel, 1, b"!".to_vec())?;
        } else {
            session.data(channel, b"abcdef".to_vec())?;
            session.extended_data(channel, 1, b"UVWXYZ".to_vec())?;
        }
        session.exit_status_request(channel, 17)?;
        session.eof(channel)
    }

    async fn signal(
        &mut self,
        channel: ChannelId,
        signal: Sig,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if matches!(signal, Sig::KILL) {
            session.extended_data(channel, 1, b" stopped".to_vec())?;
            session.exit_status_request(channel, 137)?;
            session.eof(channel)?;
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.channels.remove(&channel);
        self.ptys.remove(&channel);
        self.probe.closed.lock().unwrap().push(channel);
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        assert_eq!(name, "sftp");
        self.probe.sftp_requests.fetch_add(1, Ordering::Relaxed);
        let channel = self.channels.remove(&id).expect("SFTP channel");
        session.channel_success(id)?;
        russh_sftp::server::run(
            channel.into_stream(),
            TestFs {
                probe: self.probe.clone(),
                offsets: HashMap::new(),
            },
        )
        .await;
        Ok(())
    }
}

enum Entry {
    Directory,
    Regular(Vec<u8>),
}

impl Entry {
    fn attrs(&self) -> FileAttributes {
        let (mode, size) = match self {
            Self::Directory => (0o040755, None),
            Self::Regular(bytes) => (0o100644, Some(bytes.len() as u64)),
        };
        FileAttributes {
            size,
            permissions: Some(mode),
            ..Default::default()
        }
    }
}

struct TestFs {
    probe: Arc<Probe>,
    offsets: HashMap<String, usize>,
}

impl TestFs {
    fn attrs(&self, id: u32, path: &str) -> Result<Attrs, StatusCode> {
        let files = self.probe.files.lock().unwrap();
        let attrs = files.get(path).ok_or(StatusCode::NoSuchFile)?.attrs();
        Ok(Attrs { id, attrs })
    }
}

fn path(bytes: &[u8]) -> Result<&str, StatusCode> {
    std::str::from_utf8(bytes).map_err(|_| StatusCode::Failure)
}

fn parent(path: &str) -> &str {
    let (parent, _) = path.rsplit_once('/').unwrap_or_default();
    if parent.is_empty() { "/" } else { parent }
}

fn success(id: u32) -> Status {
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
        filename: SftpString,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let filename_path = path(filename.as_ref())?;
        let mut files = self.probe.files.lock().unwrap();
        if !matches!(files.get(parent(filename_path)), Some(Entry::Directory)) {
            return Err(StatusCode::NoSuchFile);
        }
        if flags.contains(OpenFlags::CREATE) {
            files
                .entry(filename_path.into())
                .or_insert_with(|| Entry::Regular(Vec::new()));
        }
        let Some(Entry::Regular(content)) = files.get_mut(filename_path) else {
            return Err(StatusCode::NoSuchFile);
        };
        if flags.contains(OpenFlags::TRUNCATE) {
            content.clear();
        }
        Ok(Handle {
            id,
            handle: filename.into(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let files = self.probe.files.lock().unwrap();
        let Some(Entry::Regular(content)) = files.get(path(handle.as_bytes())?) else {
            return Err(StatusCode::NoSuchFile);
        };
        let offset = offset as usize;
        if offset >= content.len() {
            return Err(StatusCode::Eof);
        }
        let end = (offset + len as usize).min(content.len());
        Ok(Data {
            id,
            data: content[offset..end].to_vec(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        bytes: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let mut files = self.probe.files.lock().unwrap();
        let Some(Entry::Regular(content)) = files.get_mut(path(handle.as_bytes())?) else {
            return Err(StatusCode::NoSuchFile);
        };
        let start = offset as usize;
        let end = start + bytes.len();
        content.resize(content.len().max(end), 0);
        content[start..end].copy_from_slice(&bytes);
        Ok(success(id))
    }

    async fn stat(&mut self, id: u32, filename: SftpString) -> Result<Attrs, Self::Error> {
        self.attrs(id, path(filename.as_ref())?)
    }

    async fn lstat(&mut self, id: u32, filename: SftpString) -> Result<Attrs, Self::Error> {
        self.attrs(id, path(filename.as_ref())?)
    }

    async fn mkdir(
        &mut self,
        id: u32,
        filename: SftpString,
        _: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let filename = path(filename.as_ref())?;
        let mut files = self.probe.files.lock().unwrap();
        if !matches!(files.get(parent(filename)), Some(Entry::Directory)) {
            return Err(StatusCode::NoSuchFile);
        }
        files.insert(filename.into(), Entry::Directory);
        Ok(success(id))
    }

    async fn opendir(&mut self, id: u32, directory: SftpString) -> Result<Handle, Self::Error> {
        let key = path(directory.as_ref())?;
        let files = self.probe.files.lock().unwrap();
        if !matches!(files.get(key), Some(Entry::Directory)) {
            return Err(StatusCode::NoSuchFile);
        }
        self.offsets.insert(key.into(), 0);
        Ok(Handle {
            id,
            handle: directory.into(),
        })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let directory = path(handle.as_bytes())?;
        let offset = self
            .offsets
            .get_mut(directory)
            .ok_or(StatusCode::NoSuchFile)?;
        let files = self.probe.files.lock().unwrap();
        let (name, entry) = files
            .iter()
            .filter(|(name, _)| name.as_str() != directory && parent(name) == directory)
            .nth(*offset)
            .ok_or(StatusCode::Eof)?;
        *offset += 1;
        let (_, name) = name.rsplit_once('/').unwrap();
        Ok(Name {
            id,
            files: vec![File::new(name, entry.attrs())],
        })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        self.offsets.remove(path(handle.as_bytes())?);
        Ok(success(id))
    }
}
