//! The SSH server another machine's butai connects to.
//!
//! It answers what a butai client already sends to a Linux or Mac host, so the
//! client needs nothing new (see `butai_client::ssh` and `::dial`):
//!
//! | the client runs | here |
//! |---|---|
//! | `ssh host '…; exec "$BUTAI" --json whoami'` | the daemon is started and [`SOCKET`] is named |
//! | `ssh -N -L <local>:/butai.sock host` | each connection is joined to the daemon |
//! | `ssh host '…; exec "$BUTAI" proxy'` | the same, over the session's own stdio |
//!
//! There is no shell behind it. A command is recognised by how it ends and
//! anything else is refused, which is also why it does not matter that the shell
//! script around those commands could never run on Windows.
//!
//! The daemon is a child of this process and not of a session, so it outlives
//! every connection. That is the difference from Windows' own sshd, which ends
//! whatever a session started when the session ends.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use butai_client::conn::connect_or_spawn;
use russh::keys::{HashAlg, PublicKey};
use russh::server::{
    Auth, ChannelOpenHandle, Config, Handler, Msg, PublicKeyOffer, Server as _, Session,
    VerifiedPublicKey,
};
use russh::{Channel, ChannelId, ChannelOpenFailure, ChannelReadHalf, ChannelWriteHalf};
use russh::{MethodKind, MethodSet};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

use super::pairing::{Store, Verdict};

/// What the far side is told the daemon's socket is called.
///
/// A name and not a path. `ssh -L` splits its argument on colons, so the real
/// `C:\Users\…` could not be passed through it.
pub const SOCKET: &str = "/butai.sock";

/// How the server introduces itself, and how `service status` knows it.
pub const BANNER: &str = "SSH-2.0-butai";

/// How long a reply may still take once the client has said it will send no
/// more. The daemon is not told: a named pipe has no half-close to say it with,
/// and on a socket the daemon takes one as a client that left, and drops the
/// reply. Without a limit every finished event stream would stay open; any
/// shorter, and a daemon that is still starting up would be cut off.
const DRAIN: Duration = Duration::from_secs(30);

/// A client with an agent full of keys offers them all before it asks for the
/// code, and each offer is an attempt.
const MAX_ATTEMPTS: usize = 24;

pub async fn run(port: u16, socket: PathBuf, store: Store) -> Result<()> {
    let mut config = Config::default();
    config.server_id = russh::SshId::Standard(
        format!("{BANNER}_{}", env!("CARGO_PKG_VERSION").replace('-', "_")).into(),
    );
    config.keys = vec![store.host_key()?];
    config.methods = methods(&store);
    config.auth_rejection_time = Duration::from_millis(200);
    config.auth_rejection_time_initial = Some(Duration::ZERO);
    config.max_auth_attempts = MAX_ATTEMPTS;
    config.max_channels = 256;
    // A client that slept or lost its network is dropped after a minute; one
    // that is only quiet is not.
    config.inactivity_timeout = None;
    config.keepalive_interval = Some(Duration::from_secs(20));
    config.keepalive_max = 3;
    config.nodelay = true;
    let config = Arc::new(config);
    let v4 = TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("port {port} is already in use"))?;
    // Not every machine has IPv6, and on Linux the wildcard above can already
    // hold the port for both.
    let v6 = TcpListener::bind(("::", port)).await.ok();
    store.set_port(port)?;
    tracing::info!("listening on port {port}");

    // Now rather than at the first connection, so a restarted machine has its
    // projects back before anybody asks.
    if let Err(e) = connect_or_spawn(&socket).await {
        tracing::warn!("the daemon did not start: {e:#}");
    }

    let mut server = Server { socket, store };
    let mut other = server.clone();
    let on_v4 = server.run_on_socket(Arc::clone(&config), &v4);
    match &v6 {
        Some(v6) => {
            let on_v6 = other.run_on_socket(config, v6);
            tokio::try_join!(on_v4, on_v6).map(|_| ())
        }
        None => on_v4.await,
    }
    .context("accept connections")
}

/// What a client may try. The code is offered only while there is one.
fn methods(store: &Store) -> MethodSet {
    let mut methods = MethodSet::empty();
    methods.push(MethodKind::PublicKey);
    if store.pairing() {
        methods.push(MethodKind::Password);
    }
    methods
}

#[derive(Clone)]
struct Server {
    socket: PathBuf,
    store: Store,
}

impl russh::server::Server for Server {
    type Handler = Client;

    fn new_client(&mut self, peer: Option<SocketAddr>) -> Client {
        Client {
            server: self.clone(),
            peer: peer.map(|p| p.ip().to_string()).unwrap_or_else(|| "?".into()),
            offered: Vec::new(),
            access: Access::None,
            sessions: HashMap::new(),
        }
    }

    fn handle_session_error(&mut self, error: russh::Error) {
        tracing::debug!("connection ended: {error}");
    }
}

/// How far a connection got.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    None,
    /// The right code, from a machine that has no key to remember it by.
    NoKey,
    Full,
}

struct Client {
    server: Server,
    peer: String,
    /// Keys this connection offered and that are not let in yet.
    offered: Vec<PublicKey>,
    access: Access,
    /// Session channels that have been opened and not yet told what to do.
    sessions: HashMap<ChannelId, Channel<Msg>>,
}

impl Client {
    fn refuse(&self) -> Auth {
        Auth::Reject {
            proceed_with_methods: Some(methods(&self.server.store)),
            partial_success: false,
        }
    }
}

const NO_KEY: &str = "The code is right, but this computer has no SSH key to remember.\r\n\
    Make one with:  ssh-keygen -t ed25519\r\n\
    Then run the same ssh command again. The code still works.\r\n";
const PAIRED: &str = "This computer can now use butai here.\r\n\
    In butai, press alt-h and type the same address.\r\n";

impl Handler for Client {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(self.refuse())
    }

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        if self.server.store.allows(offer.public_key) {
            return Ok(Auth::Accept);
        }
        if !self.offered.contains(offer.public_key) {
            self.offered.push(offer.public_key.clone());
        }
        Ok(self.refuse())
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if !self.server.store.allows(key.public_key) {
            return Ok(self.refuse());
        }
        self.access = Access::Full;
        tracing::info!("{user} connected from {}", self.peer);
        Ok(Auth::Accept)
    }

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        let store = &self.server.store;
        if store.check_code(password) != Verdict::Right {
            tracing::warn!("wrong pairing code from {}", self.peer);
            tokio::time::sleep(Duration::from_secs(1)).await;
            return Ok(self.refuse());
        }
        if self.offered.is_empty() {
            self.access = Access::NoKey;
            return Ok(Auth::Accept);
        }
        if let Err(e) = store.allow(&self.offered, &format!("{user} from {}", self.peer)) {
            tracing::error!("could not save the key: {e:#}");
            return Ok(self.refuse());
        }
        store.close_pairing();
        for key in &self.offered {
            tracing::info!(
                "paired {user} from {}: {}",
                self.peer,
                key.fingerprint(HashAlg::Sha256)
            );
        }
        self.access = Access::Full;
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.sessions.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.sessions.remove(&channel);
        Ok(())
    }

    async fn channel_open_direct_streamlocal(
        &mut self,
        channel: Channel<Msg>,
        socket_path: &str,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.access != Access::Full || socket_path != SOCKET {
            reply.reject(ChannelOpenFailure::AdministrativelyProhibited).await;
            return Ok(());
        }
        reply.accept().await;
        let (read, write) = channel.split();
        tokio::spawn(join_daemon(self.server.socket.clone(), read, write));
        Ok(())
    }

    async fn shell_request(
        &mut self,
        id: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(channel) = self.sessions.remove(&id) else { return Ok(()) };
        session.channel_success(id)?;
        let (text, code) = match self.access {
            Access::Full => (PAIRED, 0),
            _ => (NO_KEY, 1),
        };
        tokio::spawn(async move { say(&channel.split().1, text, false, code).await });
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        command: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(channel) = self.sessions.remove(&id) else { return Ok(()) };
        session.channel_success(id)?;
        let (read, write) = channel.split();
        let socket = self.server.socket.clone();
        let request = Request::read(&String::from_utf8_lossy(command));
        let access = self.access;
        tokio::spawn(async move {
            match request {
                _ if access != Access::Full => say(&write, NO_KEY, true, 1).await,
                Request::Whoami => match connect_or_spawn(&socket).await {
                    Ok(_) => {
                        let reply = serde_json::json!({ "inside_butai": false, "socket": SOCKET });
                        say(&write, &format!("{reply}\n"), false, 0).await;
                    }
                    Err(e) => say(&write, &format!("butai: {e:#}\n"), true, 1).await,
                },
                Request::Proxy => join_daemon(socket, read, write).await,
                Request::Other => {
                    let text = "butai: this port only connects butai, it runs no commands\n";
                    say(&write, text, true, 127).await;
                }
            }
        });
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Whoami,
    Proxy,
    Other,
}

impl Request {
    /// The client wraps its command in a shell script that finds the binary, so
    /// only the last words say what it wants.
    fn read(command: &str) -> Self {
        let mut words = command.split_whitespace().rev();
        match (words.next(), words.next()) {
            (Some("whoami"), Some("--json")) => Self::Whoami,
            (Some("proxy"), Some(_)) => Self::Proxy,
            _ => Self::Other,
        }
    }
}

/// Print one thing and hang up.
async fn say(to: &ChannelWriteHalf<Msg>, text: &str, stderr: bool, code: u32) {
    let text = text.as_bytes().to_vec();
    let _ = match stderr {
        true => to.extended_data_bytes(1, text).await,
        false => to.data_bytes(text).await,
    };
    hang_up(to, code).await;
}

async fn hang_up(to: &ChannelWriteHalf<Msg>, code: u32) {
    let _ = to.exit_status(code).await;
    let _ = to.eof().await;
    let _ = to.close().await;
}

/// Join one SSH channel to one connection to the daemon.
async fn join_daemon(socket: PathBuf, mut read: ChannelReadHalf, write: ChannelWriteHalf<Msg>) {
    match connect_or_spawn(&socket).await {
        Ok(daemon) => {
            let (from_daemon, to_daemon) = tokio::io::split(daemon);
            join(read.make_reader(), write.make_writer(), from_daemon, to_daemon, DRAIN).await;
            hang_up(&write, 0).await;
        }
        Err(e) => say(&write, &format!("butai: {e:#}\n"), true, 1).await,
    }
}

async fn join(
    mut from_client: impl AsyncRead + Unpin,
    mut to_client: impl AsyncWrite + Unpin,
    mut from_daemon: impl AsyncRead + Unpin,
    mut to_daemon: impl AsyncWrite + Unpin,
    drain: Duration,
) {
    let inbound = async {
        let _ = tokio::io::copy(&mut from_client, &mut to_daemon).await;
    };
    tokio::pin!(inbound);
    let mut buf = vec![0u8; 32 * 1024];
    let mut client_done = false;
    loop {
        tokio::select! {
            () = &mut inbound, if !client_done => client_done = true,
            read = from_daemon.read(&mut buf) => match read {
                Ok(n) if n > 0 => {
                    if to_client.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
                _ => return,
            },
            () = tokio::time::sleep(drain), if client_done => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_client_sends_is_recognised() {
        let find = butai_client::dial::find_binary();
        let whoami = format!(r#"{find}; "$BUTAI" ls >/dev/null 2>&1; exec "$BUTAI" --json whoami"#);
        assert_eq!(Request::read(&whoami), Request::Whoami);
        assert_eq!(Request::read(&format!(r#"{find}; exec "$BUTAI" proxy"#)), Request::Proxy);
        let from_windows = format!(r#"BUTAI_SOCKET='{SOCKET}' {find}; exec "$BUTAI" proxy"#);
        assert_eq!(Request::read(&from_windows), Request::Proxy);
        for other in ["", "proxy", "whoami", "rm -rf /", "butai --json whoami; rm x"] {
            assert_eq!(Request::read(other), Request::Other, "{other:?}");
        }
    }

    /// The daemon end of a named pipe never hears that the client is done, so
    /// this has to end by itself — after the reply it was still waiting for.
    #[tokio::test]
    async fn a_finished_client_is_let_go_after_its_reply() {
        let (client, client_far) = tokio::io::duplex(64);
        let (daemon, daemon_far) = tokio::io::duplex(64);
        let (cr, cw) = tokio::io::split(client_far);
        let (dr, dw) = tokio::io::split(daemon_far);
        let joined = tokio::spawn(join(cr, cw, dr, dw, Duration::from_millis(400)));

        let (mut client_read, mut client_write) = tokio::io::split(client);
        let (mut daemon_read, mut daemon_write) = tokio::io::split(daemon);
        client_write.write_all(b"ask").await.unwrap();
        client_write.shutdown().await.unwrap();
        let mut asked = [0; 3];
        daemon_read.read_exact(&mut asked).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        daemon_write.write_all(b"answer").await.unwrap();
        let mut answer = [0; 6];
        client_read.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"answer");
        // Both halves of the daemon's side are still open here.
        joined.await.unwrap();
    }
}
