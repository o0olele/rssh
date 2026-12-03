use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;
use rssh_config::SessionProfile;
use russh::{
    Channel, ChannelId, ChannelOpenFailure, Pty, keys,
    server::{self, Auth, Msg, Session},
};
use tokio::{net::TcpListener, task::JoinHandle};

use crate::session_manager::runtime;

pub(super) const PASSWORD: &str = "loopback-password";

#[derive(Default)]
pub(super) struct State {
    pub accepted: AtomicUsize,
    pub authenticated: AtomicUsize,
    pub shells: Mutex<Vec<(usize, ChannelId)>>,
    pub writes: Mutex<Vec<(usize, ChannelId, Vec<u8>)>>,
    pub resizes: Mutex<Vec<(usize, ChannelId, u32, u32)>>,
}

pub(super) struct Server {
    pub state: Arc<State>,
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    pub fn start(max_channels: usize) -> Self {
        let runtime = runtime();
        let listener = runtime
            .block_on(TcpListener::bind(("127.0.0.1", 0)))
            .unwrap();
        let address = listener.local_addr().unwrap();
        let key = keys::decode_secret_key(
            include_str!("../../../../rssh-ssh/src/fixtures/ecdsa-256-test-host-key"),
            None,
        )
        .unwrap();
        let config = Arc::new(server::Config {
            keys: vec![key],
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let state = Arc::new(State::default());
        let active = state.clone();
        let task = runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let connection = active.accepted.fetch_add(1, Ordering::SeqCst);
                let handler = Handler {
                    state: active.clone(),
                    connection,
                    max_channels,
                    channels: 0,
                };
                let config = config.clone();
                tokio::spawn(async move {
                    if let Ok(running) = server::run_stream(config, stream, handler).await {
                        let _ = running.await;
                    }
                });
            }
        });
        Self {
            state,
            address,
            task,
        }
    }

    pub fn profile(&self, name: &str) -> SessionProfile {
        let mut profile = SessionProfile::new(name, self.address.ip().to_string(), "window-test");
        profile.port = self.address.port();
        profile
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Handler {
    state: Arc<State>,
    connection: usize,
    max_channels: usize,
    channels: usize,
}

impl server::Handler for Handler {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == "window-test" && password == PASSWORD {
            self.state.authenticated.fetch_add(1, Ordering::SeqCst);
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.channels == self.max_channels {
            reply.reject(ChannelOpenFailure::ResourceShortage).await;
        } else {
            self.channels += 1;
            reply.accept().await;
        }
        Ok(())
    }

    async fn channel_close(&mut self, _: ChannelId, _: &mut Session) -> Result<(), Self::Error> {
        self.channels -= 1;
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
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.state.shells.lock().push((self.connection, channel));
        session.channel_success(channel)
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.state
            .resizes
            .lock()
            .push((self.connection, channel, cols, rows));
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.state
            .writes
            .lock()
            .push((self.connection, channel, data.to_vec()));
        match data {
            b"detector-a" => session.data(channel, b"**\x18B".to_vec()),
            b"detector-b" => session.data(channel, b"01 transfer probe".to_vec()),
            b"scroll-original" => session.data(channel, b"original scrollback\r\n".repeat(120)),
            b"scroll-clone" => session.data(channel, b"cloned scrollback\r\n".repeat(120)),
            _ => session.data(channel, data.to_vec()),
        }
    }
}
