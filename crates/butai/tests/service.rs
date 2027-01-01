//! The built binary, from outside: what a program that runs `butai` sees, and
//! what another machine's `ssh` gets from `butai service`.
//!
//! On Windows these are the only tests of either against the real thing.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A butai with a home of its own, and nothing inherited from the one this may
/// be running inside.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::Builder::new().prefix("bsvc").tempdir().unwrap())
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn butai(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_butai"));
        for (name, _) in std::env::vars().filter(|(name, _)| name.starts_with("BUTAI")) {
            cmd.env_remove(name);
        }
        cmd.env("BUTAI_HOME", self.path());
        cmd
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.butai().args(["kill-server", "--clear"]).stdout(Stdio::null()).status();
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn output_within(mut cmd: Command, patience: Duration) -> Option<Output> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(cmd.output()));
    rx.recv_timeout(patience).ok().map(|out| out.unwrap())
}

/// The first `butai` on a machine starts the daemon, which then outlives it. The
/// daemon must not keep hold of the pipe its starter's output goes to, or
/// whatever reads that pipe waits for the daemon to end.
#[test]
fn starting_the_daemon_does_not_hold_the_callers_pipe() {
    let home = Home::new();
    let mut ls = home.butai();
    ls.arg("ls");
    let out = output_within(ls, Duration::from_secs(40)).expect("`butai ls` never let go");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

fn key(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&path)
        .status()
        .expect("ssh-keygen");
    assert!(made.success());
    path
}

fn ssh(dir: &Path, key: &Path, port: u16, command: &str) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.arg("-T").arg("-p").arg(port.to_string()).arg("-i").arg(key);
    // None of the real user's ssh files: not read, and not written to.
    let nowhere = if cfg!(windows) { "NUL" } else { "/dev/null" };
    cmd.arg("-F").arg(nowhere);
    let hosts = format!("UserKnownHostsFile={}", dir.join("known_hosts").display());
    for option in [
        "BatchMode=yes",
        "IdentitiesOnly=yes",
        "StrictHostKeyChecking=no",
        "ConnectTimeout=10",
        &hosts,
    ] {
        cmd.arg("-o").arg(option);
    }
    cmd.arg("someone@127.0.0.1").arg(command);
    cmd
}

#[test]
fn another_machine_reaches_the_daemon_over_ssh() {
    let home = Home::new();
    let keys = tempfile::tempdir().unwrap();
    let (friend, stranger) = (key(keys.path(), "friend"), key(keys.path(), "stranger"));
    std::fs::create_dir_all(home.path().join("remote")).unwrap();
    std::fs::copy(friend.with_extension("pub"), home.path().join("remote/authorized_keys"))
        .unwrap();

    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let service = Running(
        home.butai()
            .args(["service", "run", "--port", &port.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let up = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(up.elapsed() < Duration::from_secs(20), "the service never listened");
        std::thread::sleep(Duration::from_millis(100));
    }

    // The entry it offers for another computer's config, read by ssh itself.
    let mut offer = home.butai();
    offer.args(["service", "ssh-config"]).env("COMPUTERNAME", "HERCULES");
    let offer = output_within(offer, Duration::from_secs(40)).unwrap();
    assert!(offer.status.success(), "{offer:?}");
    let config = keys.path().join("config");
    std::fs::write(&config, &offer.stdout).unwrap();
    let read =
        Command::new("ssh").arg("-F").arg(&config).args(["-G", "hercules"]).output().unwrap();
    let read = String::from_utf8_lossy(&read.stdout);
    assert!(read.lines().any(|l| l == format!("port {port}")), "{read}");
    assert!(!read.lines().any(|l| l == "hostname hercules"), "an address is given: {read}");

    let whoami = r#"BUTAI=x; "$BUTAI" ls >/dev/null 2>&1; exec "$BUTAI" --json whoami"#;
    let patience = Duration::from_secs(40);
    let out = output_within(ssh(keys.path(), &stranger, port, whoami), patience).unwrap();
    assert_eq!(out.status.code(), Some(255), "a key nobody let in");

    let out = output_within(ssh(keys.path(), &friend, port, whoami), patience).unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains(r#""socket":"/butai.sock""#), "{said} {out:?}");

    let out = output_within(ssh(keys.path(), &friend, port, "echo hello"), patience).unwrap();
    assert_eq!(out.status.code(), Some(127), "there is no shell");

    // One HTTP request through the same pipe the client's panes use.
    let mut proxy = ssh(keys.path(), &friend, port, r#"exec "$BUTAI" proxy"#);
    let mut proxy =
        proxy.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let ask = b"GET /v1/workspaces HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    proxy.stdin.as_mut().unwrap().write_all(ask).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(proxy.wait_with_output()));
    let reply = rx.recv_timeout(patience).expect("no reply through the proxy").unwrap();
    let reply = String::from_utf8_lossy(&reply.stdout).into_owned();
    assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");

    // The connection is long gone, and then the service too. The daemon is not.
    drop(service);
    let socket = home.path().join("butai.sock");
    let found = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(async { butai_protocol::local::LocalStream::connect(&socket).await.is_ok() });
    assert!(found, "the daemon ended with the service");
}
