//! The Windows half of `butai service`: where the file goes, the scheduled task
//! that runs it, and the firewall rule that lets others reach it.
//!
//! A scheduled task and not an entry in services.msc. A Windows service runs as
//! a machine account, or needs your password to run as you; the agents have to
//! run as you, with your files and your sign-ins. A task can do that from the
//! moment you sign in with no password at all, and `--at-boot` is there for a
//! machine nobody signs in to.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use butai_client::update;
use clap::{Args, Subcommand};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, ERROR_SUCCESS};
use windows_sys::Win32::System::Console::FreeConsole;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, WaitForSingleObject, CREATE_NO_WINDOW, INFINITE,
};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, SW_HIDE, SW_SHOWNORMAL, WM_SETTINGCHANGE,
};

use super::pairing::Store;

const FIREWALL_RULE: &str = "butai";
/// This network, and Tailscale's. Not the whole internet: a router that forwards
/// the port by accident should still find it closed.
const FIREWALL_FROM: &str = "LocalSubnet,100.64.0.0/10,fd7a:115c:a1e0::/48";

#[derive(Args)]
pub struct Elevated {
    #[command(subcommand)]
    what: Task,
    /// Where to write what went wrong, since this window is gone by then
    #[arg(long, global = true)]
    report: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Task {
    Register {
        #[arg(long)]
        exe: PathBuf,
        #[arg(long)]
        port: u16,
        #[arg(long)]
        user: String,
        #[arg(long)]
        at_boot: bool,
    },
    Remove {
        #[arg(long)]
        user: String,
    },
}

// ── as the user ─────────────────────────────────────────────────────────────

/// Set everything up and wait for it to answer. Returns the port.
pub fn install(port: Option<u16>, at_boot: bool, socket: &Path, store: &Store) -> Result<u16> {
    let exe = place(socket)?;
    let current = store.port().filter(|p| super::answers(*p));
    if let Some(running) = current {
        // Nothing to change, so nothing to ask an administrator for.
        if installed() && !at_boot && port.is_none_or(|p| p == running) {
            return Ok(running);
        }
    }
    let port = match port.or(current) {
        Some(port) => port,
        None => [super::PREFERRED_PORT, super::OTHER_PORT]
            .into_iter()
            .find(|p| std::net::TcpListener::bind(("0.0.0.0", *p)).is_ok())
            .context("ports 22 and 2222 are both in use — choose one with --port")?,
    };

    // Registering restarts the task, and with it a daemon the task started. Ask
    // that one to save and stop first.
    stop_daemon(socket)?;
    let (exe, port_text, user) = (exe.display().to_string(), port.to_string(), user()?);
    let mut args = vec!["register", "--exe", &exe, "--port", &port_text, "--user", &user];
    if at_boot {
        args.push("--at-boot");
    }
    as_administrator(&args, at_boot)?;

    let deadline = Instant::now() + Duration::from_secs(30);
    while !super::answers(port) {
        anyhow::ensure!(
            Instant::now() < deadline,
            "the service was installed but does not answer on port {port} — see {}",
            butai_protocol::paths::log_dir().display()
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    Ok(port)
}

pub fn uninstall(all: bool, socket: &Path) -> Result<()> {
    if installed() {
        stop_daemon(socket)?;
        as_administrator(&["remove", "--user", &user()?], false)?;
    }
    if all {
        stop_daemon(socket)?;
        let dir = install_dir()?;
        edit_path(&dir, false)?;
        // The supervisor has just been ended; Windows lets go of its file a
        // moment later.
        for _ in 0..20 {
            if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    Ok(())
}

pub fn installed() -> bool {
    user().and_then(|u| schtasks(&["/Query", "/TN", &task_name(&u)])).is_ok()
}

/// Copy this butai.exe to where it is installed, and put that on PATH.
///
/// It lives apart from the desktop app, which replaces its own folder when it
/// updates and could not while a daemon was running out of it. The same folder
/// `scripts/install.ps1` uses, so there is one `butai` however it got there.
pub fn place(socket: &Path) -> Result<PathBuf> {
    let from = std::env::current_exe().context("locate butai.exe")?;
    let dir = install_dir()?;
    let to = dir.join("butai.exe");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    update::remove_replaced(&dir);

    if !is_placed(&from, &to)? {
        stop_daemon(socket)?;
        // Whole or not at all: the service restarts as soon as this appears.
        let temp = dir.join("butai.new");
        std::fs::copy(&from, &temp).with_context(|| format!("write {}", temp.display()))?;
        update::replace(&temp, &to).with_context(|| format!("replace {}", to.display()))?;
        update::remove_replaced(&dir);
    }
    // Somebody who installs a prerelease is on the prerelease track, and without
    // this would never hear of the next one.
    if update::CURRENT.contains('-') {
        butai_client::config::Config::adopt_update_channel(update::Channel::Dev).ok();
    }
    edit_path(&dir, true)?;
    Ok(to)
}

/// Whether [`place`] would have to stop a daemon somebody may be working in.
pub fn place_interrupts(socket: &Path) -> Result<bool> {
    let from = std::env::current_exe().context("locate butai.exe")?;
    if is_placed(&from, &install_dir()?.join("butai.exe"))? {
        return Ok(false);
    }
    crate::cli::block_on(async { Ok(butai_client::conn::connect_existing(socket).await.is_ok()) })
}

fn is_placed(from: &Path, to: &Path) -> Result<bool> {
    if !to.exists() {
        return Ok(false);
    }
    let same_file = from.canonicalize().ok() == to.canonicalize().ok();
    // The command line updates itself as well, so the app can be the older one.
    // Putting its copy back would undo that.
    Ok(same_file || std::fs::read(from)? == std::fs::read(to)? || is_newer(to))
}

/// Whether the butai at `path` is a later version than this one.
fn is_newer(path: &Path) -> bool {
    let out = butai_protocol::local::background_command(path).arg("--version").output();
    let said = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    said.split_whitespace().last().is_some_and(|v| update::newer(v, update::CURRENT))
}

fn install_dir() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context("%LOCALAPPDATA% is not set")?;
    Ok(PathBuf::from(base).join("Programs").join("butai"))
}

fn stop_daemon(socket: &Path) -> Result<()> {
    crate::cli::block_on(butai_client::update::stop_daemon(socket))
}

fn user() -> Result<String> {
    let name = std::env::var("USERNAME").context("%USERNAME% is not set")?;
    Ok(match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!(r"{domain}\{name}"),
        _ => name,
    })
}

/// One per user, so two people on a machine can each have theirs.
fn task_name(user: &str) -> String {
    format!("butai-{}", user.rsplit('\\').next().unwrap_or(user))
}

/// Let go of the console window a scheduled task is given.
pub fn leave_console() {
    // SAFETY: no arguments, and nothing here writes to the console afterwards.
    unsafe { FreeConsole() };
}

/// Run `butai service elevated …` after Windows has asked the user.
fn as_administrator(args: &[&str], show: bool) -> Result<()> {
    let report = std::env::temp_dir().join(format!("butai-setup-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&report);
    let report_text = report.display().to_string();
    let line = ["service", "elevated", "--report", &report_text]
        .iter()
        .chain(args)
        .map(|a| quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let exe = wide(std::env::current_exe()?.as_os_str());
    let (verb, line) = (wide("runas".as_ref()), wide(line.as_ref()));
    // SAFETY: zeroed is valid for this plain C struct; every string is
    // NUL-terminated and outlives the call; the handle is closed once.
    let code = unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = exe.as_ptr();
        info.lpParameters = line.as_ptr();
        info.nShow = if show { SW_SHOWNORMAL } else { SW_HIDE };
        if ShellExecuteExW(&mut info) == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                anyhow::bail!("Windows needs an administrator to allow this, and it was declined");
            }
            return Err(error).context("ask Windows for administrator rights");
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        code
    };
    let said = std::fs::read_to_string(&report).unwrap_or_default();
    let _ = std::fs::remove_file(&report);
    anyhow::ensure!(code == 0, "setting up the service failed: {}", said.trim());
    Ok(())
}

// ── as administrator ────────────────────────────────────────────────────────

pub fn elevated(Elevated { what, report }: Elevated) -> Result<u8> {
    let result = match what {
        Task::Register { exe, port, user, at_boot } => register(&exe, port, &user, at_boot),
        Task::Remove { user } => {
            let name = task_name(&user);
            let _ = schtasks(&["/End", "/TN", &name]);
            let _ = netsh(&["delete", "rule", &format!("name={FIREWALL_RULE}")]);
            schtasks(&["/Delete", "/TN", &name, "/F"])
        }
    };
    if let (Err(e), Some(report)) = (&result, report) {
        let _ = std::fs::write(report, format!("{e:#}"));
    }
    result.map(|()| crate::exit::OK)
}

fn register(exe: &Path, port: u16, user: &str, at_boot: bool) -> Result<()> {
    // First, so the server's first breath does not raise Windows' own dialog.
    let _ = netsh(&["delete", "rule", &format!("name={FIREWALL_RULE}")]);
    netsh(&[
        "add",
        "rule",
        &format!("name={FIREWALL_RULE}"),
        "dir=in",
        "action=allow",
        "protocol=TCP",
        &format!("localport={port}"),
        &format!("program={}", exe.display()),
        &format!("remoteip={FIREWALL_FROM}"),
    ])
    .context("open the firewall")?;

    let name = task_name(user);
    let file = std::env::temp_dir().join(format!("butai-task-{}.xml", std::process::id()));
    std::fs::write(&file, utf16(&task_xml(&exe.display().to_string(), port, user, at_boot)))?;
    let path = file.display().to_string();
    let _ = schtasks(&["/End", "/TN", &name]);
    let create = ["/Create", "/TN", &name, "/XML", &path, "/F"];
    let created = if at_boot {
        println!("butai can start before anyone signs in.");
        println!("Windows needs your account password for that. It is not your PIN.");
        println!("Windows keeps it; butai never sees it.\n");
        // `/RP *` makes schtasks ask for it itself, on this console.
        (0..3)
            .any(|_| {
                std::process::Command::new("schtasks.exe")
                    .args(create)
                    .args(["/RU", user, "/RP", "*"])
                    .status()
                    .is_ok_and(|s| s.success())
            })
            .then_some(())
            .context("Windows did not accept the password")
    } else {
        schtasks(&create).context("create the scheduled task")
    };
    let _ = std::fs::remove_file(&file);
    created?;
    schtasks(&["/Run", "/TN", &name]).context("start the scheduled task")
}

fn task_xml(exe: &str, port: u16, user: &str, at_boot: bool) -> String {
    let (exe, user) = (escape(exe), escape(user));
    let trigger = match at_boot {
        true => "<BootTrigger><Enabled>true</Enabled></BootTrigger>".to_string(),
        false => {
            format!("<LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger>")
        }
    };
    let logon = if at_boot { "Password" } else { "InteractiveToken" };
    // Priority 5 is normal. A task's default, 7, would run every agent and every
    // build they start below everything else on the machine.
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Keeps butai running and lets your other computers connect to it.</Description></RegistrationInfo>
  <Triggers>{trigger}</Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>{logon}</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <RestartOnFailure><Interval>PT1M</Interval><Count>99</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>service run --background --port {port}</Arguments></Exec></Actions>
</Task>
"#
    )
}

fn schtasks(args: &[&str]) -> Result<()> {
    quietly("schtasks.exe", args)
}

fn netsh(args: &[&str]) -> Result<()> {
    quietly("netsh.exe", &[&["advfirewall", "firewall"], args].concat())
}

/// Run a Windows tool with no window, keeping what it said for the error.
fn quietly(program: &str, args: &[&str]) -> Result<()> {
    let out = std::process::Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .with_context(|| format!("run {program}"))?;
    // netsh reports its errors on stdout.
    let said = [out.stderr, out.stdout].concat();
    anyhow::ensure!(out.status.success(), "{}", String::from_utf8_lossy(&said).trim());
    Ok(())
}

// ── small things Windows wants ──────────────────────────────────────────────

/// Add `dir` to the user's PATH, or take it out.
///
/// Through the registry rather than `setx`, which cuts a long PATH off at 1024
/// characters, and as an expandable string, so a `%USERPROFILE%` that somebody
/// else put there stays one.
fn edit_path(dir: &Path, present: bool) -> Result<()> {
    let (subkey, name) = (wide("Environment".as_ref()), wide("Path".as_ref()));
    let dir = dir.display().to_string();
    // SAFETY: NUL-terminated names; the buffer is as long as its byte count
    // says; the key is closed on every path below.
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let opened = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        );
        anyhow::ensure!(opened == ERROR_SUCCESS, "open your PATH (error {opened})");
        let mut bytes = 0u32;
        let (none, no_data) = (std::ptr::null_mut(), std::ptr::null_mut());
        RegQueryValueExW(key, name.as_ptr(), none, std::ptr::null_mut(), no_data, &mut bytes);
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        let read = RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        );
        // Only "there is none" may be taken for an empty PATH. Any other
        // failure, and writing would throw the real one away.
        if read != ERROR_SUCCESS && !buf.is_empty() {
            RegCloseKey(key);
            anyhow::bail!("read your PATH (error {read})");
        }
        let old = String::from_utf16_lossy(&buf);
        let old = old.trim_end_matches('\0');
        let Some(new) = path_with(old, &dir, present) else {
            RegCloseKey(key);
            return Ok(());
        };
        let data = wide(new.as_ref());
        let size = (data.len() * 2) as u32;
        let set = RegSetValueExW(key, name.as_ptr(), 0, REG_EXPAND_SZ, data.as_ptr().cast(), size);
        RegCloseKey(key);
        anyhow::ensure!(set == ERROR_SUCCESS, "save your PATH (error {set})");
        // So a terminal opened from now on has it.
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            subkey.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            2000,
            std::ptr::null_mut(),
        );
    }
    Ok(())
}

/// The new PATH, or `None` when it is already right.
fn path_with(old: &str, dir: &str, present: bool) -> Option<String> {
    let is_ours = |p: &&str| p.trim_end_matches('\\').eq_ignore_ascii_case(dir);
    if old.split(';').any(|p| is_ours(&p)) == present {
        return None;
    }
    let mut parts: Vec<&str> = old.split(';').filter(|p| !p.is_empty() && !is_ours(p)).collect();
    if present {
        parts.push(dir);
    }
    Some(parts.join(";"))
}

fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

/// The encoding Task Scheduler writes its own files in.
fn utf16(text: &str) -> Vec<u8> {
    std::iter::once(0xFEFF).chain(text.encode_utf16()).flat_map(u16::to_le_bytes).collect()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Quote an argument for a Windows command line. Paths and names only: neither
/// can hold a `"`, and a trailing backslash is the one case that needs care.
fn quote(arg: &str) -> String {
    let slashes = arg.len() - arg.trim_end_matches('\\').len();
    format!("\"{arg}{}\"", "\\".repeat(slashes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_is_changed_once_and_changed_back() {
        let dir = r"C:\U\me\AppData\Local\Programs\butai";
        let old = r"%USERPROFILE%\bin;C:\Tools";
        let new = path_with(old, dir, true).unwrap();
        assert_eq!(new, format!("{old};{dir}"));
        assert_eq!(path_with(&new, dir, true), None);
        assert_eq!(path_with(&new.to_uppercase(), dir, true), None, "PATH has no case");
        assert_eq!(path_with(&new, dir, false).as_deref(), Some(old));
        assert_eq!(path_with(old, dir, false), None);
        assert_eq!(path_with("", dir, true).as_deref(), Some(dir));
    }

    #[test]
    fn the_task_survives_an_awkward_name() {
        let xml = task_xml(r"C:\Users\R&D\butai.exe", 22, r"PC\R&D", false);
        assert!(xml.contains(r"<Command>C:\Users\R&amp;D\butai.exe</Command>"));
        assert!(xml.contains("<LogonTrigger>") && xml.contains("InteractiveToken"));
        let xml = task_xml("butai.exe", 2222, "me", true);
        assert!(xml.contains("<BootTrigger>") && xml.contains("<LogonType>Password<"));
        assert!(xml.contains("--port 2222<"));
    }

    #[test]
    fn arguments_keep_their_last_backslash() {
        assert_eq!(quote(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(task_name(r"PC\paul"), "butai-paul");
    }
}
