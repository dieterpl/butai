//! The command tree and its dispatch.
//!
//! Commands fall into three groups, and which transport they use follows from
//! which group they are in:
//!
//! * **Attaching** (`new`, `attach`, bare `butai`) — hand off to `butai-client`,
//!   which speaks the framed protocol and owns the terminal.
//! * **Structured control** (`workspace`, `pane`, `agent`, `process`) — the REST
//!   face over the same socket, via [`butai_client::api`]. This is also the surface an
//!   agent running *inside* a pane shells out to; see `skills/butai/SKILL.md`.
//! * **Process modes** (`daemon`, `proxy`, `reset`, `standalone`) — no daemon
//!   conversation at all; they *are* the process.
//!
//! The legacy one-shots (`ls`, `kill-session`, `kill-server`) predate the REST
//! face and stay on the framed control path: their output is a documented
//! contract the test suite drives, and moving them would change it for no gain.

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use butai_protocol::{AttachTarget, Command, ServerMsg};
use clap::{Parser, Subcommand};

use crate::out::Out;
use butai_client::api::Api;

pub mod agent;
pub mod pane;
pub mod process;
pub mod tree;
pub mod workspace;

#[derive(Parser)]
#[command(
    name = "butai",
    version,
    about = "A terminal multiplexer with built-in editor, git tooling, and agent panes"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Cmd>,

    /// Emit JSON instead of human-readable text.
    ///
    /// The daemon's own response body is passed through unmodified, so this is
    /// exactly what the REST API returns.
    #[arg(long, global = true)]
    pub json: bool,

    // Deliberately *not* a clap `env = "BUTAI_SOCKET"` argument, which is what
    // it used to be. That filled this in from the environment before anything
    // else got a say — and since a daemon exports `$BUTAI_SOCKET` into every
    // pane it creates, "the environment" inside butai always has one, pointing
    // at the daemon drawing the pane. `BUTAI_HOME` could then never be heard,
    // so `BUTAI_HOME=~/.butai-dev butai` run from inside butai quietly attached
    // to the real daemon it was stepping away from.
    //
    // Left `None`, the question goes to `paths::socket_path`, which is the one
    // place that knows the order the two variables go in. `--socket` still
    // beats both, because that one really was typed for this command.
    //
    // A `//` comment and not a `///` one: clap renders doc comments into
    // `--help`, and this is a note for whoever edits the line, not four
    // paragraphs for everyone who types `butai pane --help`.
    /// Daemon socket to talk to [env: BUTAI_SOCKET, BUTAI_HOME]
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,

    /// Workspace to act in, by id or name.
    ///
    /// Defaults to `$BUTAI_WORKSPACE`, which every pane carries — so a command
    /// run inside butai acts on its own workspace without being told which.
    #[arg(short = 'w', long = "ws", global = true, env = "BUTAI_WORKSPACE", value_name = "WS")]
    pub ws: Option<String>,

    /// Print nothing on success; the exit code is the answer.
    #[arg(short, long, global = true)]
    pub quiet: bool,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Create a new session and attach to it
    New {
        /// Session name
        #[arg(short = 's', long)]
        session: Option<String>,
    },
    /// Attach to an existing session
    Attach {
        /// Target session name (most recent when omitted)
        #[arg(short = 't', long)]
        target: Option<String>,
    },
    /// List sessions
    Ls,
    /// Inspect and manage workspaces
    #[command(subcommand, visible_alias = "ws")]
    Workspace(workspace::WsCmd),
    /// Inspect, read and drive panes
    #[command(subcommand)]
    Pane(pane::PaneCmd),
    /// Inspect, drive and wait on agents
    #[command(subcommand)]
    Agent(agent::AgentCmd),
    /// Inspect and start managed processes
    #[command(subcommand, visible_alias = "proc")]
    Process(process::ProcCmd),
    /// Let another computer connect to this one (Windows)
    #[command(subcommand)]
    Service(crate::service::ServiceCmd),
    /// Report which pane and workspace this command is running in
    Whoami,
    /// Kill a session
    KillSession {
        #[arg(short = 't', long)]
        target: String,
    },
    /// Kill the server and all sessions. The open workspaces are remembered, so
    /// the next start comes back to them
    KillServer {
        /// Forget the remembered workspaces too, so the next start comes up
        /// empty
        #[arg(long)]
        clear: bool,
    },
    /// Update butai to the latest release, and restart the daemon onto it
    Update {
        /// Report what is available and change nothing
        #[arg(long)]
        check: bool,
        /// Install without asking
        #[arg(short = 'y', long)]
        yes: bool,
        /// Update the daemon on --socket instead of this binary
        ///
        /// The daemon does its own check, download and restart, so this
        /// reaches a machine you are not on — a forwarded socket, or an
        /// `ssh` away. It has to be allowed there: `[update] allow_remote`.
        #[arg(long, conflicts_with = "check")]
        daemon: bool,
        /// Fetch the Windows installer of a newer release and say where it is.
        /// The desktop app runs it
        #[arg(long, hide = true, conflicts_with = "daemon")]
        installer: bool,
        /// Ask nobody when `[update] check` is off: nobody typed this
        #[arg(long, hide = true)]
        unasked: bool,
    },
    /// Run the daemon in the foreground (normally spawned automatically)
    Daemon,
    /// Bridge stdin/stdout to the daemon socket (for `ssh host butai proxy`)
    Proxy,
    /// Answer an ssh prompt through the running client (set as `SSH_ASKPASS`)
    #[command(hide = true)]
    Askpass {
        /// The prompt ssh passes as its argument
        #[arg(trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    /// Put a terminal left in mouse/raw mode by a killed or crashed butai back
    /// to normal
    Reset,
    /// Run a single-process session without the daemon (no detach support)
    Standalone,
}

/// What a structured-control command needs: somewhere to talk, somewhere to
/// print, and the default workspace scope.
pub struct Ctx {
    pub api: Api,
    pub out: Out,
    pub ws: Option<String>,
}

pub fn run(cli: Cli) -> Result<u8> {
    // Destructured up front so the global flags stay usable after `command` is
    // moved into the match.
    let Cli { command, json, socket, ws, quiet } = cli;
    let socket = socket.unwrap_or_else(butai_protocol::paths::socket_path);
    let ctx_for = |socket| Ctx { api: Api::new(socket), out: Out::new(json, quiet), ws };
    match command {
        // Bare `butai`, and only bare `butai`: over ssh from inside a pane this
        // hands the machine to the butai you are already looking at, instead of
        // drawing a second workbench inside the first. An explicit `attach` or
        // `new` is a request for a TUI *here*, and is left alone.
        None if crate::handoff::try_handoff(&socket) => Ok(crate::exit::OK),
        None => butai_client::run_client(&socket, AttachTarget::Default).map(|_| crate::exit::OK),
        Some(Cmd::New { session }) => {
            butai_client::run_client(&socket, AttachTarget::New { name: session, layout: None })
                .map(|_| crate::exit::OK)
        }
        Some(Cmd::Attach { target: Some(name) }) => {
            butai_client::run_client(&socket, AttachTarget::Attach { name })
                .map(|_| crate::exit::OK)
        }
        Some(Cmd::Attach { target: None }) => {
            butai_client::run_client(&socket, AttachTarget::Default).map(|_| crate::exit::OK)
        }
        Some(Cmd::Ls) => list_sessions(&socket, &Out::new(json, quiet)).map(|_| crate::exit::OK),
        Some(Cmd::KillSession { target }) => {
            control(&socket, Command::KillSession(target)).map(|_| crate::exit::OK)
        }
        Some(Cmd::KillServer { clear }) => {
            let cmd = if clear { Command::KillServerClear } else { Command::KillServer };
            control(&socket, cmd).map(|_| crate::exit::OK)
        }
        Some(Cmd::Workspace(cmd)) => {
            let ctx = ctx_for(socket);
            block_on(async move { workspace::run(cmd, &ctx).await.map(|_| crate::exit::OK) })
        }
        Some(Cmd::Pane(cmd)) => {
            let ctx = ctx_for(socket);
            block_on(async move { pane::run(cmd, &ctx).await })
        }
        Some(Cmd::Agent(cmd)) => {
            let ctx = ctx_for(socket);
            block_on(async move { agent::run(cmd, &ctx).await })
        }
        Some(Cmd::Process(cmd)) => {
            let ctx = ctx_for(socket);
            block_on(async move { process::run(cmd, &ctx).await })
        }
        Some(Cmd::Service(cmd)) => crate::service::run(cmd, &socket, &Out::new(json, quiet)),
        Some(Cmd::Whoami) => whoami(&Out::new(json, quiet), &socket).map(|_| crate::exit::OK),
        Some(Cmd::Update { check, yes, daemon, installer, unasked }) => {
            let out = Out::new(json, quiet);
            if installer {
                update_installer(&out, check, unasked)
            } else if daemon {
                update_daemon(&socket, &out, yes || quiet)
            } else {
                update(&socket, &out, check, yes || quiet)
            }
        }
        Some(Cmd::Daemon) => butai_server::run_daemon(&socket).map(|_| crate::exit::OK),
        Some(Cmd::Proxy) => crate::proxy::run(&socket).map(|_| crate::exit::OK),
        // Run by ssh, never by hand: the answer is the only thing on stdout, and
        // a non-zero exit is how ssh learns the prompt was cancelled.
        Some(Cmd::Askpass { prompt }) => match butai_client::askpass::ask(&prompt.join(" "))? {
            Some(answer) => {
                println!("{answer}");
                Ok(crate::exit::OK)
            }
            None => Ok(1),
        },
        // Stands alone on purpose: no nesting guard, no daemon, so it works
        // from whatever shell the wedged terminal left you in.
        Some(Cmd::Reset) => butai_client::term::reset_terminal().map(|_| crate::exit::OK),
        Some(Cmd::Standalone) => {
            let target = AttachTarget::New { name: Some("standalone".into()), layout: None };
            crate::standalone::run(target).map(|_| crate::exit::OK)
        }
    }
}

/// `butai whoami` — answer "where am I?" for a program running inside a pane.
///
/// The whole agent-facing surface rests on a pane being able to identify
/// itself, so this is the first thing a skill file tells an agent to run. When
/// `$BUTAI_PANE` is unset the answer is "not inside butai", which is exactly the
/// check a caller should make before issuing any control command.
///
/// `socket` is the *resolved* socket this invocation would talk to, not
/// `$BUTAI_SOCKET`, so it is always answered — outside a pane too, where the env
/// var is unset. That makes `ssh host butai --json whoami` the way to learn a
/// remote daemon's socket path, which `ssh -L` needs and cannot guess: it
/// forwards the path verbatim without shell expansion, and `~/.butai/butai.sock`
/// is not guaranteed anyway (with no home directory it lives under `/tmp`).
fn whoami(out: &Out, socket: &std::path::Path) -> Result<()> {
    let pane = crate::cli::pane::own_pane();
    let ws = std::env::var("BUTAI_WORKSPACE").ok().filter(|s| !s.trim().is_empty());
    // The agent that spawned this one, when one did. Read from the environment
    // like the rest, so it stays a question this command answers offline.
    let parent = crate::cli::pane::parent_pane();
    let inside = pane.is_some();
    let value = serde_json::json!({
        "inside_butai": inside,
        "pane": pane.map(|p| p.0),
        "workspace": ws,
        "parent": parent.map(|p| p.0),
        "socket": socket.display().to_string(),
        "endpoint": butai_protocol::local::endpoint(socket)?,
    });
    out.emit_owned(&value, |w| {
        match pane {
            Some(p) => {
                writeln!(w, "pane {p}")?;
                if let Some(ws) = &ws {
                    writeln!(w, "workspace {ws}")?;
                }
                if let Some(parent) = parent {
                    writeln!(w, "parent {parent}")?;
                }
            }
            None => writeln!(w, "not inside a butai pane ($BUTAI_PANE is unset)")?,
        }
        writeln!(w, "socket {}", socket.display())?;
        Ok(())
    })
}

/// The desktop app's half of an update. The app and the `butai.exe` in it are one
/// version, so comparing this build is comparing that app.
fn update_installer(out: &Out, check_only: bool, unasked: bool) -> Result<u8> {
    use butai_client::update;

    let (config, _) = butai_client::config::Config::load();
    let offer = if unasked && !update::enabled(config.update.check) {
        None
    } else {
        update::check_installer(config.update.channel)?
    };
    let path = match &offer {
        Some(offer) if !check_only => Some(update::download_installer(offer)?),
        _ => None,
    };
    let value = serde_json::json!({
        "current": update::CURRENT,
        "update_available": offer.is_some(),
        "latest": offer.map(|o| o.version),
        "installer": path,
    });
    out.emit_owned(&value, |w| Ok(writeln!(w, "{value}")?))?;
    Ok(crate::exit::OK)
}

/// `butai update` — the deliberate form of the prompt the workbench raises.
///
/// It differs from that prompt in three ways, all of them because this one was
/// typed. It ignores `[update] declined_version`, since asking is what changing
/// your mind looks like. It reports what a launch check swallows — no network,
/// no release for this target, an install directory owned by root — because
/// somebody is waiting on an answer. And a `no` here is only "not now": it
/// writes nothing, where the workbench's `no` is remembered for that version.
///
/// It also stops after the swap rather than reopening a workbench. The daemon
/// is down and the next `butai` starts it on the new build, which is what
/// somebody at a shell prompt asked for.
fn update(socket: &std::path::Path, out: &Out, check_only: bool, assume_yes: bool) -> Result<u8> {
    use butai_client::update;

    let current = update::CURRENT;
    // The config of *this* install — a dev butai on its own `BUTAI_HOME` reads
    // its own, which is the whole way the two tracks stay apart.
    //
    // Warnings are said out loud here rather than swallowed, which they are on
    // the paths that only *read* a key or two. A config this could not parse
    // falls back to the defaults, and the default channel is stable: an install
    // that believes it is on the dev track would go quiet for months and the
    // one line explaining why would be the one nobody printed.
    let (config, warnings) = butai_client::config::Config::load();
    if !out.is_quiet() {
        for w in &warnings {
            eprintln!("butai: config: {w}");
        }
    }
    let Some(offer) = update::check(config.update.channel)? else {
        let value = serde_json::json!({
            "current": current,
            "target": update::TARGET,
            "update_available": false,
        });
        out.emit_owned(&value, |w| {
            writeln!(w, "butai {current} is the latest")?;
            Ok(())
        })?;
        return Ok(crate::exit::OK);
    };

    let value = serde_json::json!({
        "current": current,
        "latest": offer.version,
        "target": update::TARGET,
        "asset": offer.asset,
        "install_path": offer.install.display().to_string(),
        "update_available": true,
    });
    out.emit_owned(&value, |w| {
        writeln!(w, "butai {} is available — you have {current}", offer.version)?;
        writeln!(w, "  {}", offer.asset)?;
        writeln!(w, "  into {}", offer.install.display())?;
        Ok(())
    })?;
    if check_only {
        return Ok(crate::exit::OK);
    }

    // Ahead of the question, because neither answer to it could be honoured.
    //
    // Stopping this daemon means killing every workspace, and one of those
    // panes is the one this command is typing into — so the `kill-server`
    // below would kill *this process*, between staging the new binary and
    // putting it in place. The daemon would be gone, the binary unchanged, and
    // nothing left running to restart it: every other client then sits on
    // "reconnecting" forever, because a client connects to a daemon and never
    // spawns one. `scripts/install.sh` has refused this since it was written
    // and points at this command, which is why this command has to refuse too.
    //
    // `--check` is deliberately above this: reporting what is available costs
    // nobody anything, wherever it is run from.
    if butai_client::inside_daemon(socket) {
        anyhow::bail!(
            "this would stop the daemon that owns the pane you are typing in, \
             killing this command halfway. run `butai update --daemon` — the \
             daemon updates itself and restarts, and this pane comes back with \
             it — or run `butai update` from outside butai"
        );
    }

    if !assume_yes && !confirm_update()? {
        // Deliberately not written to `declined_version`: a command you typed
        // and then answered no to means "not now", and silencing this version
        // everywhere is not what it asked for.
        eprintln!("not updated");
        return Ok(crate::exit::OK);
    }

    let quiet_step = |msg: &str| {
        if !out.is_quiet() {
            eprintln!("{msg}");
        }
    };
    quiet_step(&format!("downloading {}", offer.asset));
    let staged = update::stage(&offer)?;
    quiet_step("stopping the daemon (your workspaces are saved and come back)");
    block_on(async { update::apply(&staged, socket).await })?;

    // `apply` leaves nothing of butai running, and the workbench path execs into
    // the new build from here. There is nothing to exec into from a bare `butai
    // update`, so the daemon is started again explicitly: without it the machine
    // sits with no daemon until the next command happens to spawn one, and the
    // workspaces this just promised would come back are not up.
    //
    // By install path, never `current_exe()` — the rename above turned this
    // process's own path into a deleted inode of the *old* build.
    quiet_step("starting the daemon on the new version");
    let restarted = butai_client::conn::spawn_daemon_at(staged.install_path(), socket);
    if let Err(e) = &restarted {
        eprintln!("updated, but the daemon did not start: {e:#}");
        eprintln!("the next butai command will start it");
    }

    out.emit_owned(
        &serde_json::json!({
            "updated_to": staged.version,
            "from": current,
            "daemon_restarted": restarted.is_ok(),
        }),
        |w| {
            writeln!(w, "updated {current} -> {}", staged.version)?;
            Ok(())
        },
    )?;
    Ok(crate::exit::OK)
}

/// Hand the whole update to the daemon on `socket` — `butai update --daemon`.
///
/// The point is the machine this is *not* running on. Over a forwarded socket
/// or `ssh host butai update --daemon`, the daemon there checks, downloads,
/// verifies and restarts onto the new build itself; updating this binary would
/// leave that one exactly as it was, which is the version skew the updater
/// exists to end.
///
/// There is no `--check` counterpart, and deliberately: a check the daemon
/// answers and something else acts on is a version that can change in between,
/// so the daemon takes one request and reports what it did. That is also why
/// the confirmation below names no version — nothing here knows one yet.
///
/// [`Api::remote`], never `Api::new`: a socket that is not answering means the
/// daemon this was aimed at is not there, and spawning a *local* one to update
/// instead would be the opposite of what was asked.
fn update_daemon(socket: &std::path::Path, out: &Out, assume_yes: bool) -> Result<u8> {
    if !assume_yes && !confirm_daemon_update(socket)? {
        eprintln!("not updated");
        return Ok(crate::exit::OK);
    }

    // The daemon holds the connection open for the download, so this is a wait
    // with nothing on screen unless it is said out loud.
    if !out.is_quiet() {
        eprintln!("asking the daemon on {} to update itself", socket.display());
    }
    let body = block_on(async move {
        Api::remote(socket.to_path_buf()).post("/v1/update", &serde_json::Value::Null).await
    })?;
    let dto: butai_protocol::api::UpdateDto = serde_json::from_slice(&body).with_context(|| {
        format!("parse the daemon's answer: {}", String::from_utf8_lossy(&body))
    })?;

    out.emit_owned(&serde_json::to_value(&dto)?, |w| {
        match (&dto.latest, dto.updating) {
            (Some(v), true) => writeln!(w, "daemon updating {} -> {v}", dto.current)?,
            _ => writeln!(w, "daemon is on {}, the latest", dto.current)?,
        }
        Ok(())
    })?;
    if dto.updating && !out.is_quiet() {
        eprintln!("it is restarting; your workspaces are saved and come back");
    }
    Ok(crate::exit::OK)
}

/// Ask on the terminal. `n` unless somebody types `y`, and `n` when there is
/// nobody there to type: a pipeline that wanted this to go through says so with
/// `--yes` rather than being surprised by a binary swap.
fn confirm_update() -> Result<bool> {
    use std::io::BufRead;

    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        anyhow::bail!("not a terminal — pass --yes to install without asking");
    }
    eprint!("install it? [y/N] ");
    std::io::stderr().flush()?;

    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// The same question for `--daemon`, naming the socket instead of a version.
///
/// It cannot name a version: the check is the daemon's, and it has not been
/// asked yet. What it can name is *which* butai is about to be replaced, which
/// is the part worth being sure about when the answer is a machine you are not
/// sitting at.
fn confirm_daemon_update(socket: &std::path::Path) -> Result<bool> {
    use std::io::BufRead;

    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        anyhow::bail!("not a terminal — pass --yes to update without asking");
    }
    eprintln!("this updates the daemon on {}, not this binary", socket.display());
    eprint!("it will restart, dropping attached clients. go ahead? [y/N] ");
    std::io::stderr().flush()?;

    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// Run one async command to completion.
///
/// A fresh runtime per invocation: the CLI does a handful of round-trips and
/// exits, so startup cost dwarfs anything a shared runtime would save.
pub fn block_on<T, F: std::future::Future<Output = Result<T>>>(fut: F) -> Result<T> {
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(fut)
}

/// `butai ls` — the framed control path, with `--json` layered on top.
///
/// Sessions come back as [`butai_protocol::SessionInfo`], which is not a REST DTO
/// and has no route, so the JSON here is serialized by the CLI rather than
/// passed through from the daemon. Everything structured that *does* have a
/// route goes through `butai workspace` instead.
fn list_sessions(socket: &std::path::Path, out: &Out) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let reply = rt.block_on(butai_client::conn::control_request(socket, Command::ListSessions))?;
    let sessions = match reply {
        ServerMsg::SessionList(sessions) => sessions,
        ServerMsg::Error(e) => anyhow::bail!("{e}"),
        other => anyhow::bail!("unexpected reply: {other:?}"),
    };
    out.emit_owned(&sessions, |w| {
        if sessions.is_empty() {
            writeln!(w, "no sessions")?;
        }
        for s in &sessions {
            writeln!(
                w,
                "{}: {} window{} ({} client{}) [{}]",
                s.name,
                s.windows,
                if s.windows == 1 { "" } else { "s" },
                s.attached_clients,
                if s.attached_clients == 1 { "" } else { "s" },
                s.cwd.display(),
            )?;
        }
        Ok(())
    })
}

/// One-shot framed control command whose only interesting outcome is success.
fn control(socket: &std::path::Path, command: Command) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        match butai_client::conn::control_request(socket, command).await? {
            ServerMsg::Ok => Ok(()),
            // kill-server acknowledgment.
            ServerMsg::Detached { .. } => Ok(()),
            ServerMsg::Error(e) => anyhow::bail!("{e}"),
            other => anyhow::bail!("unexpected reply: {other:?}"),
        }
    })
}
