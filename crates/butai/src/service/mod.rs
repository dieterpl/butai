//! `butai service` — reach this machine from another one.
//!
//! On Linux and macOS the system's own sshd already does this and nothing here
//! is needed. Windows has no Unix sockets for `ssh -L` to forward, its shells
//! cannot run the script the client sends, and its sshd ends whatever a session
//! started. So butai brings a small SSH server of its own ([`server`]), a way to
//! let a machine in without copying keys about ([`pairing`]), and on Windows the
//! scheduled task and firewall rule that keep it there ([`windows`]).
//!
//! The daemon itself still never listens on the network. This is a separate
//! process, it runs only where somebody turned it on, and it has no shell.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Subcommand;

use crate::out::Out;
use pairing::Store;

mod pairing;
mod server;
#[cfg(windows)]
mod windows;

/// What an ordinary SSH client tries when it is given no port.
const PREFERRED_PORT: u16 = 22;
/// When something else has that one — Windows' own OpenSSH server, usually.
#[cfg(windows)]
const OTHER_PORT: u16 = 2222;

#[derive(Subcommand)]
pub enum ServiceCmd {
    /// Install the background service, and let another computer connect (Windows)
    Install {
        /// Port to listen on. 22 when it is free, otherwise 2222
        #[arg(long)]
        port: Option<u16>,
        /// Start with the machine instead of when you sign in. Windows asks for
        /// your password once, because it needs it to do that
        #[arg(long)]
        at_boot: bool,
    },
    /// Remove the background service
    Uninstall {
        /// Remove the installed butai.exe and its PATH entry too. Your projects
        /// and settings in ~/.butai stay
        #[arg(long)]
        all: bool,
    },
    /// Show a one-time code that lets another computer in
    Pair,
    /// Print the entry for ~/.ssh/config on another computer, which then
    /// reaches this one by name
    SshConfig,
    /// Say whether the service is installed and answering
    Status,
    /// Put this butai.exe where it is installed, and on PATH
    #[command(hide = true)]
    Place {
        /// Only say whether that would stop a daemon that is running
        #[arg(long)]
        check: bool,
    },
    /// The SSH server itself
    #[command(hide = true)]
    Run {
        #[arg(long)]
        port: Option<u16>,
        /// Detach from the console and restart the server whenever it stops
        #[arg(long)]
        background: bool,
        /// Stop when stdin closes: run by `--background`, which holds it open
        #[arg(long)]
        supervised: bool,
    },
    /// The half of `install` and `uninstall` that needs an administrator
    #[cfg(windows)]
    #[command(hide = true)]
    Elevated(windows::Elevated),
}

pub fn run(cmd: ServiceCmd, socket: &Path, out: &Out) -> Result<u8> {
    match cmd {
        ServiceCmd::Run { port, background: true, .. } => supervise(port)?,
        ServiceCmd::Run { port, supervised, .. } => serve(port, supervised, socket)?,
        ServiceCmd::Pair => {
            let store = Store::open()?;
            let port = running_port(&store)?;
            invite(&store, port, out)?;
        }
        ServiceCmd::SshConfig => {
            let entry = ssh_config(&alias(), addresses().first(), running_port(&Store::open()?)?);
            let value = serde_json::json!({ "name": alias(), "ssh_config": entry });
            out.emit_owned(&value, |w| Ok(write!(w, "{entry}")?))?;
        }
        ServiceCmd::Status => status(out)?,
        #[cfg(windows)]
        ServiceCmd::Install { port, at_boot } => {
            let store = Store::open()?;
            let port = windows::install(port, at_boot, socket, &store)?;
            invite(&store, port, out)?;
        }
        #[cfg(windows)]
        ServiceCmd::Uninstall { all } => windows::uninstall(all, socket)?,
        #[cfg(windows)]
        ServiceCmd::Place { check: true } => {
            let value = serde_json::json!({ "interrupts": windows::place_interrupts(socket)? });
            out.emit_owned(&value, |w| Ok(writeln!(w, "{value}")?))?;
        }
        #[cfg(windows)]
        ServiceCmd::Place { check: false } => {
            let path = windows::place(socket)?.display().to_string();
            out.emit_owned(&serde_json::json!({ "path": path }), |w| Ok(writeln!(w, "{path}")?))?;
        }
        #[cfg(windows)]
        ServiceCmd::Elevated(task) => return windows::elevated(task),
        #[cfg(not(windows))]
        ServiceCmd::Install { .. } | ServiceCmd::Uninstall { .. } | ServiceCmd::Place { .. } => {
            anyhow::bail!(
                "this is for Windows. Here, butai is reached through the machine's own SSH \
                 server and needs no service"
            )
        }
    }
    Ok(crate::exit::OK)
}

// ── running it ──────────────────────────────────────────────────────────────

fn serve(port: Option<u16>, supervised: bool, socket: &Path) -> Result<()> {
    // The daemon this starts opens its first project where it stands, and a
    // scheduled task stands in `C:\Windows\System32`.
    if let Some(home) = std::env::home_dir() {
        let _ = std::env::set_current_dir(home);
    }
    let logs = butai_protocol::paths::log_dir();
    std::fs::create_dir_all(&logs).ok();
    let (writer, _guard) =
        tracing_appender::non_blocking(tracing_appender::rolling::daily(&logs, "service.log"));
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,russh=warn".into()),
        )
        .with_ansi(false)
        .init();

    let store = Store::open()?;
    let port = port.or_else(|| store.port()).unwrap_or(PREFERRED_PORT);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let result = rt.block_on(async {
        tokio::select! {
            done = server::run(port, socket.to_path_buf(), store) => done,
            () = replaced() => {
                tracing::info!("butai was updated, restarting");
                Ok(())
            }
            () = orphaned(), if supervised => Ok(()),
        }
    });
    if let Err(e) = &result {
        tracing::error!("{e:#}");
    }
    // The stdin reader never finishes, and waiting for it would be forever.
    rt.shutdown_background();
    result
}

/// Resolves once the file this process was started from is a different one. The
/// next start is then the new build, without anybody having to be allowed to
/// restart a scheduled task.
async fn replaced() {
    let stamp = || {
        let file = std::env::current_exe().ok()?.metadata().ok()?;
        Some((file.len(), file.modified().ok()?))
    };
    let Some(mine) = stamp() else { return std::future::pending().await };
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        // Missing is the moment between the old file leaving and the new one
        // landing; wait for the new one.
        if stamp().is_some_and(|now| now != mine) {
            return;
        }
    }
}

/// Resolves when the process that started this one is gone.
async fn orphaned() {
    use tokio::io::AsyncReadExt;
    let mut byte = [0u8; 1];
    while !matches!(tokio::io::stdin().read(&mut byte).await, Ok(0) | Err(_)) {}
}

/// Keep a server running. What the scheduled task starts.
fn supervise(port: Option<u16>) -> Result<()> {
    #[cfg(windows)]
    windows::leave_console();
    let exe = std::env::current_exe().context("locate butai")?;
    loop {
        let mut cmd = butai_protocol::local::background_command(&exe);
        cmd.args(["service", "run", "--supervised"]);
        if let Some(port) = port {
            cmd.args(["--port", &port.to_string()]);
        }
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // A failure to start is a file being replaced as often as not.
        if let Ok(mut child) = cmd.spawn() {
            // `wait` would close the pipe that tells the child we are alive.
            let _alive = child.stdin.take();
            let _ = child.wait();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

// ── telling people about it ─────────────────────────────────────────────────

fn running_port(store: &Store) -> Result<u16> {
    store
        .port()
        .filter(|p| answers(*p))
        .context("the service is not running — start it with: butai service install")
}

/// What to add to `~/.ssh/config` on another computer. There is no `User`: the
/// server lets in keys, whatever name they come with.
fn ssh_config(alias: &str, address: Option<&IpAddr>, port: u16) -> String {
    let address = address.map_or_else(|| alias.to_string(), IpAddr::to_string);
    format!("Host {alias}\n    HostName {address}\n    Port {port}\n")
}

/// What this machine is called in that entry. Windows always sets the variable,
/// and nowhere else is the service installed.
fn alias() -> String {
    alias_from(&std::env::var("COMPUTERNAME").unwrap_or_default())
}

/// A computer's name as one word `ssh` takes literally: a space would make two
/// of it, and `*`, `?` and `!` make a pattern.
fn alias_from(name: &str) -> String {
    let word: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' })
        .collect();
    match word.trim_matches('-') {
        "" => "butai".into(),
        word => word.into(),
    }
}

/// Open a pairing and say what to do with it.
fn invite(store: &Store, port: u16, out: &Out) -> Result<()> {
    let code = store.new_code()?;
    let fingerprint = store.host_fingerprint()?;
    let addresses = addresses();
    let to = |ip: &IpAddr| match port {
        PREFERRED_PORT => ip.to_string(),
        // The one spelling that `ssh` and butai's own machine picker both take.
        _ => format!("ssh://{ip}:{port}"),
    };
    let destinations: Vec<String> = addresses.iter().map(to).collect();
    let first = destinations.first().cloned().unwrap_or_else(|| "<this computer>".into());
    let minutes = pairing::CODE_LIFETIME.as_secs() / 60;
    let name = alias();
    let entry = ssh_config(&name, addresses.first(), port);
    let value = serde_json::json!({
        "destination": first,
        "other_destinations": destinations.get(1..).unwrap_or_default(),
        "command": format!("ssh {first}"),
        "code": code,
        "expires_in": pairing::CODE_LIFETIME.as_secs(),
        "fingerprint": fingerprint,
        "port": port,
        "name": name,
        "ssh_config": entry,
    });
    out.emit_owned(&value, |w| {
        writeln!(w, "On the other computer:")?;
        writeln!(w, "  1. Run:   ssh {first}")?;
        writeln!(w, "     Answer yes if the fingerprint is {fingerprint}")?;
        writeln!(w, "  2. Type this code as the password:   {code}")?;
        writeln!(w, "  3. In butai, press alt-h and type:   {first}")?;
        for other in destinations.iter().skip(1) {
            writeln!(w, "On the same network, {other} works too.")?;
        }
        writeln!(w, "The code works once, for {minutes} minutes.")?;
        writeln!(w)?;
        writeln!(w, "To say {name} instead of the address, add this to ~/.ssh/config there:")?;
        write!(w, "{entry}")?;
        Ok(())
    })
}

fn status(out: &Out) -> Result<()> {
    let store = Store::open()?;
    let port = store.port();
    let answering = port.is_some_and(answers);
    #[cfg(windows)]
    let installed = windows::installed();
    #[cfg(not(windows))]
    let installed = false;
    let paired = store.keys().len();
    let value = serde_json::json!({
        "installed": installed,
        "answering": answering,
        "port": port,
        "paired_keys": paired,
    });
    out.emit_owned(&value, |w| {
        writeln!(w, "installed    {}", if installed { "yes" } else { "no" })?;
        match port {
            Some(port) if answering => writeln!(w, "answering    yes, on port {port}")?,
            _ => writeln!(w, "answering    no")?,
        }
        writeln!(w, "paired keys  {paired}")?;
        Ok(())
    })
}

/// Whether this service, and not some other SSH server, answers on `port` here.
fn answers(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let wait = Duration::from_secs(2);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, wait) else { return false };
    let _ = stream.set_read_timeout(Some(wait));
    let mut banner = [0u8; server::BANNER.len()];
    // A server may wait for the client to speak first.
    let _ = stream.write_all(b"SSH-2.0-butai_status\r\n");
    stream.read_exact(&mut banner).is_ok() && banner == server::BANNER.as_bytes()
}

/// This machine's addresses, the one most likely to work from anywhere first.
fn addresses() -> Vec<IpAddr> {
    // Connecting a UDP socket sends nothing. It only asks the system which of
    // its addresses it would use to get there.
    let towards = |target: [u8; 4]| -> Option<IpAddr> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        socket.connect((Ipv4Addr::from(target), 9)).ok()?;
        Some(socket.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
    };
    let mut found: Vec<IpAddr> =
        towards([100, 100, 100, 100]).filter(is_tailscale).into_iter().collect();
    found.extend(towards([1, 1, 1, 1]).filter(|ip| !found.contains(ip)));
    found
}

/// Tailscale hands out 100.64.0.0/10, which reaches this machine from anywhere.
fn is_tailscale(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_computers_name_becomes_one_ssh_takes() {
        for (name, alias) in [
            ("HERCULES", "hercules"),
            ("DESKTOP-QI5SLAO", "desktop-qi5slao"),
            ("Paul's PC*", "paul-s-pc"),
            ("", "butai"),
        ] {
            assert_eq!(alias_from(name), alias, "{name:?}");
        }
        assert_eq!(
            ssh_config("hercules", Some(&"100.101.102.103".parse().unwrap()), 2222),
            "Host hercules\n    HostName 100.101.102.103\n    Port 2222\n"
        );
    }

    #[test]
    fn tailscale_addresses_are_told_apart() {
        for (ip, yes) in [
            ("100.85.1.2", true),
            ("100.127.0.1", true),
            ("100.128.0.1", false),
            ("10.0.0.1", false),
        ] {
            assert_eq!(is_tailscale(&ip.parse().unwrap()), yes, "{ip}");
        }
    }
}
