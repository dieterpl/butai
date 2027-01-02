# Windows (experimental alpha)

## The installer

`butai-setup-<version>.exe`, from a release, is everything in one file. Run it
and butai opens in a window of its own. It installs, for you and not for the
whole machine:

- **the desktop app**, which is the browser client in a window, with an icon on the
  desktop and in the Start menu;
- **`butai.exe`** in `%LOCALAPPDATA%\Programs\butai`, on your `PATH`, with the
  daemon and the terminal client. Both show the same projects.

Closing the window leaves butai in the tray, next to the clock. Windows may keep
the icon behind the `^` there; drag it out to see it all the time. Click it to open
the window again, right-click it for the menu. **Start with Windows** in that menu,
or under **butai** in the window's, starts it in the tray when you sign in. Quitting
leaves your agents running too.

The installer is not signed, so Windows SmartScreen says it does not recognise
it: **More info → Run anyway**.

## Updates

The app looks for a newer version when it starts and once a day, and asks before
it does anything. In the tray it waits with the question until you open the window. **Update → Check for updates…** asks now. It downloads the new
installer, checks it against the release's checksum, closes, and opens again.

`butai.exe` updates itself as on Linux and macOS: it asks when you open the
terminal client, or run `butai update`. To update the PC from another computer, set
`allow_remote = true` under `[update]` in the PC's config, then use the update row
of that machine under SETTINGS → MACHINES.

Whichever comes first, neither puts an older `butai.exe` back. An install from a
prerelease follows the prereleases; `[update] channel` in
`%USERPROFILE%\.butai\config.toml` changes that, and `check = false` turns the
asking off.

## From your other computers

The first start asks whether to use this PC from your other computers. Say yes,
allow it once as administrator, and a window shows an address and a code. On the
other computer:

```sh
ssh 100.101.102.103        # the address it shows; the password is the code
```

Then press `alt-h` in butai there and type the same address. From butai 1.4 you
can start with `alt-h`: it asks for the fingerprint and the code itself. The PC
needs no OpenSSH server, and the other computer needs no new version of butai.

**Connect → Connect another computer…** in the app makes a code for the next one.
**Connect → Copy SSH config** copies an entry for `~/.ssh/config` on the other
computer, which can then use the PC's name instead of the address, in `ssh` and in
the `alt-h` list. The same from a terminal:

| | |
| --- | --- |
| `butai service install` | turn it on. `--at-boot` also runs it while nobody is signed in; Windows asks for your account password once, not your PIN |
| `butai service pair` | a new code |
| `butai service ssh-config` | print that entry |
| `butai service status` | whether it is installed and answering |
| `butai service uninstall` | turn it off |

What that sets up:

- **A scheduled task**, `butai-<user>`, that runs butai as you and starts it again
  if it stops. It is in Task Scheduler, not in services.msc.
- **butai's own SSH server**, on port 22, or 2222 when 22 is taken. It carries
  butai and nothing else: there is no shell, no file copy and no other forwarding.
- **A firewall rule** for that port, open to your own network and to Tailscale.

A code works once, for ten minutes, and five wrong guesses end it. What it adds
is the SSH key the other computer offered, as a line in
`%USERPROFILE%\.butai\remote\authorized_keys`; delete the line to shut that
computer out. The log is `service.log` in `%USERPROFILE%\.butai\logs`.

Programs started this way with `--at-boot` have no desktop: a window an agent
opens is not shown. Sign in to your agents once at the PC first. Drives that
Windows connects when you sign in, such as network drives and Google Drive, are
not there either.

The folder picker starts at the list of drives, with your own folder on top. `..`
in a drive leads back to it.

## The terminal client

The `butai.exe` binary runs the same terminal workbench, CLI, and persistent
background daemon as Linux and macOS. Use Windows Terminal on Windows 10 1809+
or Windows 11; the pane backend uses Windows ConPTY. Git commands require Git
for Windows on `PATH`. Install agent CLIs separately as usual.

The native Windows TUI is experimental alpha. Frequent crashes have been
reported; it is unsuitable for reliable daily use. Linux and macOS keep their
existing interface and defaults.

## Build and run

Install Rust 1.89+ and Visual Studio C++ Build Tools (Desktop development with
C++), then run from the repository root:

```powershell
cargo build --release -p butai
.\target\release\butai.exe
```

`cargo run -p butai -- standalone` runs the TUI with a temporary daemon.
The release workflow builds `x86_64-pc-windows-msvc` natively and packages a
`butai.exe` tarball. `scripts/install.ps1` downloads that artifact, checks its
SHA256SUMS entry, and adds the installation directory to the user's PATH. It
accepts `-Version` and `-InstallDir`, or `BUTAI_VERSION` and `BUTAI_INSTALL_DIR`.
Windows assets become available when a release containing this port is cut.
`scripts/desktop.sh` builds the installer.

## Display compatibility

The Windows TUI alpha defaults to `[ui] glyphs = "ascii"`: borders, arrows, spinners
and meters use single-column ASCII alternatives that do not require a special
font. Normal text, accented characters, CJK and emoji remain Unicode. This is
a display setting; copied text and saved pane output retain their original
characters. Linux and macOS keep their Unicode default.

For the original symbols with a terminal font that supports them, add:

```toml
[ui]
glyphs = "unicode"
```

The Windows client enables UTF-8 while attached and defers wrapping at the last
column so painting the bottom-right corner cannot scroll the whole interface.
It restores the previous console modes and encoding when it exits.

## Shells and configuration

State and configuration live in `%USERPROFILE%\.butai`, with the same
`BUTAI_HOME`, `BUTAI_SOCKET` and `BUTAI_SESSION_FILE` overrides. Windows defaults
to `%COMSPEC%` (`cmd.exe`). To use PowerShell, put this in `config.toml`:

```toml
[general]
default_shell = "pwsh.exe"
```

Process commands use `/D /C` with a temporary batch file for cmd,
`-EncodedCommand` for PowerShell, and `-c` for Unix-style shells. Write `.butai.toml` commands for the configured shell.
Agent lookup respects `PATHEXT`, including npm's `.cmd` wrappers. It searches the
daemon's `PATH`, then `PATH` as Windows has it now, so an agent installed while
butai runs is found without a restart, then the folders agents install to. The
`codex.exe` inside the Codex desktop app is found too. One installed inside WSL is
not: it is a Linux program, and needs butai inside WSL. Batch agents
launch through Windows PowerShell so their paths and arguments survive quoting.

## Local transport and remote hosts

The socket path remains the endpoint identity and the location of its lock
file. Windows maps the absolute path to a deterministic named pipe; it does
not create an AF_UNIX socket file there. The pipe ACL grants access only to the
current user and SYSTEM, and rejects network clients. HTTP and the framed
pane protocol share that pipe. Unix keeps its existing socket transport,
terminal recovery and daemon detachment code.

`butai proxy` exposes either protocol over standard input/output. SSH connections
from Windows to Unix hosts bridge a local named pipe to one `ssh ... butai proxy`
process per connection; Unix clients continue using socket forwarding and SSH
multiplexing. Windows needs OpenSSH on `PATH` and a working noninteractive key
or agent setup for remote workspaces.

To update a connected Unix server from the Windows client, enable the existing
remote updater in that server's `~/.butai/config.toml`:

```toml
[update]
channel = "dev"
allow_remote = true
```

Run `:reload-config` on that server's tab, then use `:update` there or select
the server's update action under SETTINGS → MACHINES. The server downloads
its own platform's release, verifies its checksum and restarts; connected
clients detach and saved workspaces return. Only published releases appear
in the updater; CI artifacts do not. Use `channel = "stable"` to follow stable
releases instead of betas.

## Current limits

- Content search skips binary files and files larger than 1 MiB.
- CPU, RAM and disk telemetry use Windows APIs. Network, swap and temperature
  samplers that use `/proc` or Mach are unavailable on Windows. Disks are the
  fixed drives: card readers, mapped network drives, `subst` letters and cloud
  drives such as Google Drive are left out.
- Shell rows keep their shell label because ConPTY has no Unix foreground
  process-group query. Automatic SSH handoff detection is Unix-only; use the
  host picker on Windows.
- A Windows machine is reached through `butai service`, not through Windows' own
  OpenSSH server: that one ends what a session started when the session ends.
- The desktop app shows this PC. Other machines are added in the terminal client.

CI builds and lints the Windows target, tests named-pipe lifecycle and both
protocols, and exercises ConPTY with a managed process and a batch agent.
Linux and macOS run the existing workspace regression suite.

## Alpha artifacts

The `develop` CI run builds a native MSVC Windows executable and uploads a
`butai-windows-tui-alpha-<commit>` artifact after its Windows tests pass. The ZIP
contains `butai.exe`, `VERSION.txt`, `SHA256SUMS`, the license and this guide.
The underlying build version is `1.3.0-dev.3.beta.2`, which sorts after `1.3.0-dev.2` on the
development update channel. Tagged releases still build all supported targets.
