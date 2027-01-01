//! The client's half of `~/.butai/config.toml`.
//!
//! One file, two readers. This one takes `[general] prefix`, `[keys]`,
//! `[theme]`, `[ui]` and `[[remote]]` — everything about how a workbench looks
//! and answers; the daemon's [`ServerConfig`](butai_server::config::ServerConfig)
//! takes the shell, the scrollback and `[[agents]]`. Neither struct declares
//! the other's tables and serde ignores what it does not know, so each side
//! parses the whole file and sees only its own part.
//!
//! Splitting them is the point. A palette is not something a daemon can have an
//! opinion about — two people on one daemon can want different ones — and a
//! scrollback budget is not something a client can enforce. Keeping one struct
//! meant every field looked shared whether it was or not.
//!
//! **Writes are surgical.** `save_ui`, `save_default_agent`,
//! `save_declined_version` and `save_remote`/`forget_remote` rewrite a single
//! key or block through
//! `toml_edit` and leave every other key, comment and blank line where it was,
//! because this is a file a person edits by hand.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The palette a config with no `[theme] name` gets.
pub const DEFAULT_THEME: &str = "blueprint-dark";

/// How many workspaces `[views]` remembers a page for.
///
/// A bound rather than a housekeeping pass, because there is nothing to base a
/// pass on: a workspace closed on a machine that is not connected today is
/// indistinguishable from one that will be back on Monday, and a client that
/// pruned every key it could not currently see would forget every other machine
/// in the fleet the moment it started alone.
///
/// So the table is a fixed-size recency list instead. Sixty-four is well past
/// what anyone keeps open and small enough that the whole thing is a screenful
/// — and the eviction is what makes it true that opening a project once does
/// not leave a line in the file forever. [`Config::save_view_at`] has the
/// ordering it evicts by.
pub const VIEWS_CAP: usize = 64;

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub keys: HashMap<String, String>,
    pub theme: Theme,
    pub ui: UiConfig,
    /// `[[remote]]` blocks: other daemons whose workspaces join this one's tab
    /// bar. Connected at start, so they are there without a gesture every
    /// morning.
    pub remote: Vec<RemoteDef>,
    /// `[update]`: whether to look for a newer release, and which one was
    /// turned down.
    pub update: UpdateConfig,
    /// `[booth]`: how BOOTH's fleet, and the tab bar after it, is ordered.
    pub booth: BoothConfig,
    /// `[views]`: the space each workspace was last looking at, keyed by the
    /// machine it is on and the directory it is open in.
    ///
    /// ```toml
    /// [views]
    /// "local:/media/nvme/Projects/butai" = "git"
    /// "gpu-box:/srv/diffusion" = "files"
    /// ```
    ///
    /// **Held as words rather than as [`Page`](crate::chrome::Page)s**, and
    /// that is the version-skew policy this module states at the top, applied
    /// to a value instead of a key: a page name a newer butai writes is one
    /// this build has never heard of, and deserialising straight into an enum
    /// would fail the whole file's parse over one line about one project.
    /// [`Page::space_named`](crate::chrome::Page::space_named) is what reads
    /// them back, and a word it does not know is a line that is ignored.
    ///
    /// Written by the workbench, not by hand — see [`crate::views`], which owns
    /// the key's shape and the cap that keeps this table from growing a line
    /// per project you ever opened.
    pub views: HashMap<String, String>,
    /// `[[prompts]]`: template prompts, kept for sending to an agent or
    /// copying. The footer's `[prompts]` button lists them.
    ///
    /// ```toml
    /// [[prompts]]
    /// name = "review this diff"
    /// text = "Review the staged diff for bugs and risky changes."
    /// ```
    ///
    /// These are only the file's own blocks. The built-ins (`coordinator`,
    /// `worker`, `loop`, `watch`) are merged in by [`crate::roles::prompts`]: a
    /// block with a built-in's name replaces it, and `hidden = true` hides it.
    pub prompts: Vec<PromptTemplate>,
    /// `[[roles]]`: roles of your own, listed in the spawn picker beside the
    /// built-ins. See [`crate::roles::RoleDef`].
    pub roles: Vec<crate::roles::RoleDef>,
}

/// `[booth]`.
#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct BoothConfig {
    /// The fleet's order, as the `o` menu and the FLEET chip spell it: `tree`,
    /// `needs you`, `newest`, `a-z`, `role` or `custom`. Unset or unknown is
    /// `tree`.
    pub order: String,
    /// Machines folded in the fleet, by label.
    pub folded_machines: Vec<String>,
    /// Projects whose worktrees are folded away: `machine:/repository/.git`.
    pub folded_projects: Vec<String>,
    /// Projects and worktrees whose chats are folded away: `machine:/folder`.
    pub folded: Vec<String>,
    /// COMPUTE's `cluster` block is folded to its one row.
    pub folded_cluster: bool,
}

/// One `[[prompts]]` block: a name to pick it by and the text it sends.
#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct PromptTemplate {
    pub name: String,
    pub text: String,
    /// The role an agent started with this prompt is given. Unset on a block
    /// that replaces a built-in keeps the built-in's role.
    pub role: Option<String>,
    /// Hide the built-in prompt of this name. What deleting one writes.
    pub hidden: bool,
}

/// One `[[remote]]` block.
///
/// ```toml
/// [[remote]]
/// host = "gpu-box"            # an ssh destination: alias, or user@host
/// # name = "gpu"              # tab badge; defaults to the destination
/// # ssh_args = ["-p", "2222"] # extra ssh flags, before the destination
///
/// [[remote]]
/// socket = "/tmp/fwd.sock"    # instead of ssh: an already-forwarded socket
/// ```
///
/// `host` and `socket` are the two ways in, and are mutually exclusive: one
/// runs `ssh … butai proxy`, the other connects to a socket that is already
/// reachable (an `ssh -N -L` forward).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct RemoteDef {
    /// Tab badge. Defaults to the ssh destination, or the socket's file stem.
    pub name: Option<String>,
    /// ssh destination.
    pub host: Option<String>,
    /// Extra ssh arguments, placed before the destination.
    pub ssh_args: Vec<String>,
    /// A socket reachable from here, instead of dialling ssh ourselves.
    pub socket: Option<String>,
    /// `BUTAI_SOCKET` for the far daemon. Normally left unset so the far `butai`
    /// resolves its own default and finds the daemon already running there,
    /// rather than starting a second one on a path nothing else uses.
    pub socket_path: Option<String>,
}

/// `[update]`.
///
/// ```toml
/// [update]
/// check = true                 # look for a newer release at all
/// channel = "stable"           # or "dev": prereleases too
/// declined_version = "1.1.0"   # written when you answer no; that one stops asking
/// ```
///
/// `check` and `declined_version` are client-side, because the client is the
/// side that can ask a question and the side that owns the binary a person
/// actually runs. `channel` is the exception: the daemon declares it too, since
/// it checks for itself when asked to update. Each side still ignores the other
/// keys, and serde ignores what it does not know.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Ask GitHub whether a newer release exists. On by default: an update you
    /// are not told about is one you do not get.
    ///
    /// This is the only outbound request a butai client makes. Turning it off
    /// — here, or with `BUTAI_NO_UPDATE_CHECK` for a packaged install whose
    /// updates arrive some other way — stops it entirely.
    pub check: bool,
    /// Which releases to follow: `"stable"` — every tag cut on `main`, and the
    /// default — or `"dev"`, which takes the `-dev.N` prereleases as well.
    ///
    /// It belongs to the *install*, and lands here because the config is the
    /// only per-install thing there is: a dev butai run with its own
    /// `BUTAI_HOME` carries this key, and the stable one beside it never sees
    /// it. Installing a dev build does not set it — a build is a file, and the
    /// track it came from is not recorded in one.
    pub channel: crate::update::Channel,
    /// A version that was offered and turned down.
    ///
    /// Answering no to the prompt is an answer about *that release*, not about
    /// updating: it is written here so 1.1.0 stops asking, and left behind when
    /// 1.2.0 comes out so that one asks once of its own. Cleared by hand, or by
    /// `butai update`, which ignores it — somebody who types the command has
    /// changed their mind by definition.
    pub declined_version: Option<String>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self { check: true, channel: crate::update::Channel::default(), declined_version: None }
    }
}

impl UpdateConfig {
    /// Whether `version` is the one already turned down.
    pub fn declined(&self, version: &str) -> bool {
        self.declined_version.as_deref() == Some(version)
    }
}

/// `[general]`, client side. The daemon's struct declares a different set of
/// keys from the same table.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct General {
    pub prefix: String,
    /// Agent spawned straight away by the AGENTS `+` button, skipping the
    /// picker. `None` — the default — asks every time.
    ///
    /// Held as a name rather than an index so it survives reordering
    /// `[[agents]]`, and checked against `GET /v1/agents` before it is saved:
    /// a pin left behind by a renamed agent should cost a keystroke, not fail
    /// every spawn.
    pub default_agent: Option<String>,
    /// Whether a `butai` run over ssh inside a pane may pull its machine into
    /// this tab bar on its own.
    ///
    /// On by default: it is the whole point of typing `butai` after `ssh`, and
    /// the far side only announces itself when it has already confirmed it is
    /// inside a butai pane. Turn it off if you would rather connect hosts
    /// deliberately with `[+ host]`.
    ///
    /// Read here rather than by the daemon because the daemon does not dial —
    /// it reports the announcement and this side decides.
    pub remote_auto_attach: bool,
    /// Read macOS's Option-composed characters back as the Alt layer.
    ///
    /// On a Mac, Option is a compose key, not a modifier: Option-o types `ø`
    /// and no terminal ever reports Alt. That is a keyboard setting, not a bug
    /// — but it means the whole Alt layer is dead out of the box for most Mac
    /// users, and nothing on screen says why.
    ///
    /// So the client maps the characters back. `ø` becomes Alt-o, but only for
    /// the characters the workbench actually binds: `∫` is Option-b, which
    /// nothing binds, so it stays a character you can type.
    ///
    /// Defaults to on when this client runs on macOS. The cost is that the
    /// mapped characters cannot be typed into a pane, which matters if you
    /// write Danish or Norwegian — turn it off, and either use the `{prefix}`
    /// layer, which reaches everything the Alt layer does, or set your terminal
    /// to send Alt (Terminal.app: "Use Option as Meta Key"; iTerm2: Left Option
    /// = "Esc+"; Ghostty: `macos-option-as-alt = true`).
    pub option_as_alt: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            prefix: "C-b".into(),
            default_agent: None,
            remote_auto_attach: true,
            option_as_alt: cfg!(target_os = "macos"),
        }
    }
}

/// `[ui]` table: chrome geometry. Global — the rail geometry applies to every
/// workspace at once, so resizing one rail reflows the whole workbench.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Font-compatible graphics on Windows; Unicode on Unix.
    pub glyphs: crate::glyphs::Glyphs,
    /// Width of the left rail (agents/processes/system) in cells.
    pub left_rail: Option<u16>,
    /// Width of the right (changes) rail in cells.
    pub right_rail: Option<u16>,
    /// Rows given to the PROCESSES section of the left rail; AGENTS takes
    /// whatever is left over after this and `system_height`.
    pub procs_height: Option<u16>,
    /// Rows given to the SYSTEM gauges at the foot of the left rail.
    pub system_height: Option<u16>,
    /// Width of BOOTH's FLEET column, where its border has been dragged.
    /// Unset is BOOTH's own share of the terminal.
    pub booth_fleet: Option<u16>,
    /// Width of BOOTH's COMPUTE column, the same way.
    pub booth_compute: Option<u16>,
    /// Width of the DOCKER page's list column, where its split was dragged.
    pub docker_list: Option<u16>,
    /// Width of the GIT page's REFS/HISTORY column, the same way.
    pub git_list: Option<u16>,
    /// Zen mode: rails down to status strips. Written when it is toggled, so
    /// a workbench left in zen opens in zen.
    pub zen: bool,
    /// Which network interfaces the SYSTEM rail draws.
    pub net: NetSelect,
    /// Which mounted filesystems the SYSTEM rail draws.
    pub disks: DiskSelect,
    /// Whether a URL on screen is marked up as a hyperlink for the terminal
    /// butai is drawn on, so the pointer can follow it.
    ///
    /// On by default: it is an OSC sequence a terminal that does not know it
    /// discards, which is every terminal we could find, and tmux before 3.4
    /// drops it as well. Off is for the one that turns out to *print* it —
    /// and the picker (`alt-f`) keeps working either way, because it never
    /// leaves this client.
    pub links: bool,
    /// How long, in milliseconds, BOOTH's fleet cursor rests on a row before
    /// the stage loads that agent. Moving faster than this loads only where
    /// you stop. `0` loads every row on the way, as before.
    pub stage_settle_ms: u64,
}

impl UiConfig {
    /// [`Self::stage_settle_ms`] as the delay [`crate::scroll::Settle`] takes.
    pub fn stage_settle(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.stage_settle_ms)
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            glyphs: crate::glyphs::Glyphs::default(),
            left_rail: None,
            right_rail: None,
            procs_height: None,
            system_height: None,
            booth_fleet: None,
            booth_compute: None,
            docker_list: None,
            git_list: None,
            zen: false,
            net: NetSelect::default(),
            disks: DiskSelect::default(),
            links: true,
            stage_settle_ms: crate::scroll::STAGE_SETTLE.as_millis() as u64,
        }
    }
}

/// `[ui] net`: which interfaces get a NET gauge.
///
/// ```toml
/// [ui]
/// net = "all"                      # every real link, capped (the default)
/// # net = "auto"                   # one: the default route, else the busiest
/// # net = ["enp1s0", "vpn-tunnel"] # exactly these, in this order
/// ```
///
/// The daemon publishes every interface it can see and says what each one *is*;
/// this is the client's side of that bargain. A list is honoured literally —
/// name a bridge and you get the bridge — because an explicit request is not
/// something to second-guess.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum NetSelect {
    Mode(NetMode),
    Named(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetMode {
    /// One gauge: whichever interface carries the default route, else the
    /// busiest real link. What the rail did before it could hold more than one.
    Auto,
    /// Every link that is up and not double-counted, capped so a docker host
    /// with three dozen interfaces does not eat the rail.
    All,
}

impl Default for NetSelect {
    fn default() -> Self {
        Self::Mode(NetMode::All)
    }
}

/// `[ui] disks`: which mounts get a DSK gauge.
///
/// ```toml
/// [ui]
/// disks = "all"                  # every real disk, capped (the default)
/// # disks = "auto"               # one: the filesystem holding /
/// # disks = ["/", "/media/fast"] # exactly these, in this order
/// # disks = []                   # none, and the rail keeps the rows
/// ```
///
/// The same bargain [`NetSelect`] states, for the same reason: the daemon
/// publishes every mount and says what each one *is*, and this is the client's
/// side of it. A list is honoured literally — name `/dev/shm` and you get the
/// tmpfs — because an explicit request is not something to second-guess.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum DiskSelect {
    Mode(DiskMode),
    Named(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiskMode {
    /// One gauge: the filesystem holding `/`, else the largest real disk.
    Auto,
    /// Every real disk, capped so a docker host — where each image layer is a
    /// mount — does not eat the rail.
    All,
}

impl Default for DiskSelect {
    fn default() -> Self {
        Self::Mode(DiskMode::All)
    }
}

/// The workbench's rail geometry: the two rail widths plus the section heights
/// inside them.
///
/// A `None` height means the section sizes itself to the terminal, which is how
/// every one of them starts out. Layout mode's ↑/↓ keys pin it to a row count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RailGeom {
    pub left_w: u16,
    pub right_w: u16,
    /// Rows for PROCESSES; AGENTS gets the remainder of the rail.
    pub procs_h: Option<u16>,
    /// Rows for the SYSTEM gauges.
    pub system_h: Option<u16>,
}

/// `[theme]`: a palette name plus per-role overrides.
///
/// ```toml
/// [theme]
/// name = "blueprint-dark"   # built-in, or ~/.butai/themes/<name>.toml
/// accent = "#ff8800"        # override one role without writing a theme file
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Theme {
    /// A built-in palette, or a file in the themes directory.
    pub name: String,
    /// Accepted and ignored: it named a syntect theme back when the daemon ran
    /// files through syntect for its own editor pane. Source is coloured from
    /// the same roles as the rest of the chrome now. Kept so an existing config
    /// neither breaks nor has the key mistaken for a role override.
    pub syntax_theme: String,
    /// Every other key in the table: role name -> color. Kept loose so an
    /// unknown role warns during theme resolution instead of failing the whole
    /// config parse, matching this module's version-skew policy.
    #[serde(flatten)]
    pub colors: HashMap<String, String>,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            name: DEFAULT_THEME.into(),
            syntax_theme: "base16-ocean.dark".into(),
            colors: HashMap::new(),
        }
    }
}

impl Theme {
    /// Role overrides to apply over the named palette, sorted so warnings come
    /// out in a stable order. `syntax_theme` is not a role and is excluded.
    pub fn role_overrides(&self) -> Vec<(&str, &str)> {
        let mut out: Vec<(&str, &str)> =
            self.colors.iter().map(|(k, v)| (legacy_role_alias(k), v.as_str())).collect();
        out.sort_by_key(|(k, _)| *k);
        out
    }
}

/// Pre-role key names, kept working: `border` and `border_focused` were the
/// whole theme surface before roles existed.
fn legacy_role_alias(key: &str) -> &str {
    match key {
        "border" => "rule",
        "border_focused" => "rule_focus",
        other => other,
    }
}

impl Config {
    /// `~/.butai/config.toml`. The same file the daemon reads its own half of.
    pub fn path() -> PathBuf {
        butai_protocol::paths::config_path()
    }

    /// Load from the default path; missing file yields defaults. Returns
    /// human-readable warnings (parse fallback, and so on).
    pub fn load() -> (Self, Vec<String>) {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let cfg = match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    warnings.push(format!("{}: {e}; using defaults", path.display()));
                    Config::default()
                }
            },
            Err(_) => Config::default(),
        };
        (cfg, warnings)
    }

    /// Pin (or clear) the agent the AGENTS `+` button spawns without asking.
    pub fn save_default_agent(name: Option<&str>) -> std::io::Result<()> {
        Self::save_default_agent_at(&Self::path(), name)
    }

    /// [`save_default_agent`](Self::save_default_agent) against an explicit
    /// path (tests).
    pub fn save_default_agent_at(path: &Path, name: Option<&str>) -> std::io::Result<()> {
        edit_config(path, |doc| {
            let general = table(doc, "general");
            match name {
                Some(name) => general["default_agent"] = toml_edit::value(name),
                // Unpinning drops the key rather than writing an empty string,
                // so the file goes back to looking like one that never set it.
                None => {
                    if let Some(t) = general.as_table_like_mut() {
                        t.remove("default_agent");
                    }
                }
            }
        })
    }

    /// Write the rail geometry back into `[ui]`, preserving every other key and
    /// comment in the file. The counterpart read is
    /// [`crate::chrome::geom_from_config`].
    pub fn save_ui(geom: RailGeom) -> std::io::Result<()> {
        Self::save_ui_at(&Self::path(), geom)
    }

    /// [`save_ui`](Self::save_ui) against an explicit path (tests).
    pub fn save_ui_at(path: &Path, geom: RailGeom) -> std::io::Result<()> {
        edit_config(path, |doc| {
            let ui = table(doc, "ui");
            ui["left_rail"] = toml_edit::value(geom.left_w as i64);
            ui["right_rail"] = toml_edit::value(geom.right_w as i64);
            // A section with no pinned height sizes itself to the terminal, and
            // that is a real state rather than a missing one — so clearing it
            // removes the key instead of writing a number back.
            for (key, value) in [("procs_height", geom.procs_h), ("system_height", geom.system_h)] {
                match value {
                    Some(h) => ui[key] = toml_edit::value(h as i64),
                    None => {
                        if let Some(t) = ui.as_table_like_mut() {
                            t.remove(key);
                        }
                    }
                }
            }
        })
    }

    /// Write the page widths a border drag sets back into `[ui]`:
    /// `booth_fleet`, `booth_compute`, `docker_list` and `git_list`. The
    /// counterpart read is [`crate::chrome::page_widths_from_config`].
    ///
    /// Unset is the page working its own width out, which is a real state, so
    /// it removes the key the way a cleared rail height does.
    pub fn save_page_widths(w: crate::chrome::PageWidths) -> std::io::Result<()> {
        Self::save_page_widths_at(&Self::path(), w)
    }

    /// [`save_page_widths`](Self::save_page_widths) against an explicit path
    /// (tests).
    pub fn save_page_widths_at(path: &Path, w: crate::chrome::PageWidths) -> std::io::Result<()> {
        edit_config(path, |doc| {
            let ui = table(doc, "ui");
            for (key, value) in [
                ("booth_fleet", w.booth.fleet),
                ("booth_compute", w.booth.compute),
                ("docker_list", w.docker),
                ("git_list", w.git),
            ] {
                match value {
                    Some(n) => ui[key] = toml_edit::value(n as i64),
                    None => {
                        if let Some(t) = ui.as_table_like_mut() {
                            t.remove(key);
                        }
                    }
                }
            }
        })
    }

    /// Whether the workbench is in zen mode: `[ui] zen`.
    pub fn save_zen(on: bool) -> std::io::Result<()> {
        Self::save_zen_at(&Self::path(), on)
    }

    /// [`save_zen`](Self::save_zen) against an explicit path (tests).
    pub fn save_zen_at(path: &Path, on: bool) -> std::io::Result<()> {
        edit_config(path, |doc| {
            table(doc, "ui")["zen"] = toml_edit::value(on);
        })
    }

    /// Select a palette: `[theme] name`.
    ///
    /// Only the name. The role overrides beside it in that table are hand
    /// written and stay that way — the SETTINGS page picks a theme, and a page
    /// that also rewrote `accent = "#ff8800"` would be silently discarding
    /// something the file's owner typed on purpose.
    pub fn save_theme_name(name: &str) -> std::io::Result<()> {
        Self::save_theme_name_at(&Self::path(), name)
    }

    /// [`save_theme_name`](Self::save_theme_name) against an explicit path.
    pub fn save_theme_name_at(path: &Path, name: &str) -> std::io::Result<()> {
        edit_config(path, |doc| {
            table(doc, "theme")["name"] = toml_edit::value(name);
        })
    }

    /// Whether a `butai` run over ssh inside a pane may pull its machine in.
    pub fn save_remote_auto_attach(on: bool) -> std::io::Result<()> {
        Self::save_remote_auto_attach_at(&Self::path(), on)
    }

    /// [`save_remote_auto_attach`](Self::save_remote_auto_attach) against an
    /// explicit path.
    pub fn save_remote_auto_attach_at(path: &Path, on: bool) -> std::io::Result<()> {
        edit_config(path, |doc| {
            table(doc, "general")["remote_auto_attach"] = toml_edit::value(on);
        })
    }

    /// Whether URLs are marked up as hyperlinks for the terminal butai draws on.
    pub fn save_links(on: bool) -> std::io::Result<()> {
        Self::save_links_at(&Self::path(), on)
    }

    /// [`save_links`](Self::save_links) against an explicit path (tests).
    pub fn save_links_at(path: &Path, on: bool) -> std::io::Result<()> {
        edit_config(path, |doc| {
            table(doc, "ui")["links"] = toml_edit::value(on);
        })
    }

    /// Remember that a release was offered and turned down.
    ///
    /// The prompt has two answers and this is what the second one means: not
    /// "later" but "not this one". `esc` dismisses the box without coming here,
    /// which is the way to be asked again next launch.
    pub fn save_declined_version(version: &str) -> std::io::Result<()> {
        Self::save_declined_version_at(&Self::path(), version)
    }

    /// [`save_declined_version`](Self::save_declined_version) against an
    /// explicit path (tests).
    pub fn save_declined_version_at(path: &Path, version: &str) -> std::io::Result<()> {
        edit_config(path, |doc| {
            table(doc, "update")["declined_version"] = toml_edit::value(version);
        })
    }

    /// Whether to look for a newer release at all: `[update] check`.
    pub fn save_update_check(on: bool) -> std::io::Result<()> {
        Self::save_update_check_at(&Self::path(), on)
    }

    /// [`save_update_check`](Self::save_update_check) against an explicit path.
    pub fn save_update_check_at(path: &Path, on: bool) -> std::io::Result<()> {
        edit_config(path, |doc| {
            table(doc, "update")["check"] = toml_edit::value(on);
        })
    }

    /// Which releases to follow: `[update] channel`.
    pub fn save_update_channel(channel: crate::update::Channel) -> std::io::Result<()> {
        Self::save_update_channel_at(&Self::path(), channel)
    }

    /// Follow `channel`, unless the file already says which one.
    pub fn adopt_update_channel(channel: crate::update::Channel) -> std::io::Result<()> {
        Self::adopt_update_channel_at(&Self::path(), channel)
    }

    /// [`adopt_update_channel`](Self::adopt_update_channel) against an explicit
    /// path (tests).
    pub fn adopt_update_channel_at(
        path: &Path,
        channel: crate::update::Channel,
    ) -> std::io::Result<()> {
        edit_config(path, |doc| {
            let update = table(doc, "update");
            if update.get("channel").is_none() {
                update["channel"] = toml_edit::value(channel.as_str());
            }
        })
    }

    /// [`save_update_channel`](Self::save_update_channel) against an explicit
    /// path.
    pub fn save_update_channel_at(
        path: &Path,
        channel: crate::update::Channel,
    ) -> std::io::Result<()> {
        edit_config(path, |doc| {
            table(doc, "update")["channel"] = toml_edit::value(channel.as_str());
        })
    }

    /// Remember which space a workspace was last looking at: one line of
    /// `[views]`.
    pub fn save_view(key: &str, page: crate::chrome::Page) -> std::io::Result<()> {
        Self::save_view_at(&Self::path(), key, page)
    }

    /// [`save_view`](Self::save_view) against an explicit path (tests).
    ///
    /// **One key, like every other writer here, and for one more reason than
    /// the rest.** Two workbenches are routinely open at once — that is what
    /// the whole client is for — and each holds its own idea of where every
    /// project was left. Writing the table back whole would mean the second one
    /// to quit erased what the first one learned; setting the line it is
    /// actually about leaves every other project's alone.
    ///
    /// **The table's order is its recency, and the eviction runs on that.** A
    /// key being written is removed and re-appended rather than updated where
    /// it sits, so the file reads oldest-first and the entries that fall off the
    /// front are the projects nobody has looked at in the longest time. It costs
    /// a rewritten line and buys an LRU with nothing extra in the file to
    /// explain — no timestamps, no counters, nothing for a person reading their
    /// own config to have to decode. The cost is that a comment written beside
    /// one of these lines does not survive the next visit to that project; the
    /// rest of the file keeps every comment it had, as always.
    pub fn save_view_at(path: &Path, key: &str, page: crate::chrome::Page) -> std::io::Result<()> {
        edit_config(path, |doc| {
            let Some(views) = table(doc, "views").as_table_like_mut() else { return };
            views.remove(key);
            views.insert(key, toml_edit::value(page.label()));
            while views.len() > VIEWS_CAP {
                // The front is the least recently written, by the rule above.
                // `break` rather than a bare unwrap: an empty table cannot be
                // over the cap, so this cannot happen — and if it ever does, a
                // config write is not the place to panic.
                let Some(oldest) = views.iter().next().map(|(k, _)| k.to_string()) else { break };
                views.remove(&oldest);
            }
        })
    }

    /// Remember a machine connected from `[+ host]`, as a `[[remote]]` block.
    ///
    /// **Only a deliberate connection is written.** A machine that announced
    /// itself from inside a pane is adopted for the session and left out of the
    /// file: a week of `ssh`-ing around would otherwise turn every morning into
    /// a startup that dials nine machines and waits on the seven that are
    /// asleep. Typing `[+ host]` is the act that says "this one is mine".
    ///
    /// Idempotent by `host`, because reconnecting the same machine on Tuesday
    /// must not leave two blocks behind — and re-picking a host you already have
    /// is the ordinary way to recover from a dropped tunnel.
    pub fn save_remote(name: Option<&str>, host: &str, ssh_args: &[String]) -> std::io::Result<()> {
        Self::save_remote_at(&Self::path(), name, host, ssh_args)
    }

    /// [`save_remote`](Self::save_remote) against an explicit path (tests).
    pub fn save_remote_at(
        path: &Path,
        name: Option<&str>,
        host: &str,
        ssh_args: &[String],
    ) -> std::io::Result<()> {
        edit_config(path, |doc| {
            let remotes = array_of_tables(doc, "remote");
            if remotes.iter().any(|t| t.get("host").and_then(|v| v.as_str()) == Some(host)) {
                return;
            }
            let mut t = toml_edit::Table::new();
            t["host"] = toml_edit::value(host);
            if let Some(name) = name.filter(|n| *n != host) {
                t["name"] = toml_edit::value(name);
            }
            if !ssh_args.is_empty() {
                let mut arr = toml_edit::Array::new();
                for a in ssh_args {
                    arr.push(a.as_str());
                }
                t["ssh_args"] = toml_edit::value(arr);
            }
            remotes.push(t);
        })
    }

    /// Store a template prompt, replacing one that already has this name.
    ///
    /// Replace rather than append, so saving the same name twice edits the
    /// prompt instead of leaving two rows with one label in the picker.
    pub fn save_prompt(name: &str, text: &str) -> std::io::Result<()> {
        Self::save_prompt_at(&Self::path(), name, text)
    }

    /// [`save_prompt`](Self::save_prompt) against an explicit path (tests).
    pub fn save_prompt_at(path: &Path, name: &str, text: &str) -> std::io::Result<()> {
        edit_config(path, |doc| {
            let prompts = array_of_tables(doc, "prompts");
            if let Some(t) = prompts.iter_mut().find(|t| str_at(t, "name") == Some(name)) {
                t["text"] = toml_edit::value(text);
                t.remove("hidden");
                return;
            }
            let mut t = toml_edit::Table::new();
            t["name"] = toml_edit::value(name);
            t["text"] = toml_edit::value(text);
            prompts.push(t);
        })
    }

    /// Remember the fleet's order, as `[booth] order`.
    pub fn save_fleet_order(label: &str) -> std::io::Result<()> {
        Self::save_fleet_order_at(&Self::path(), label)
    }

    /// [`save_fleet_order`](Self::save_fleet_order) against an explicit path
    /// (tests).
    pub fn save_fleet_order_at(path: &Path, label: &str) -> std::io::Result<()> {
        edit_config(path, |doc| {
            if !doc.contains_table("booth") {
                doc["booth"] = toml_edit::table();
            }
            doc["booth"]["order"] = toml_edit::value(label);
        })
    }

    /// Remember what is folded in BOOTH, under `[booth]`. A list with nothing in
    /// it is no key, and neither is a cluster that is open.
    pub fn save_folds_at(path: &Path, folds: &crate::chrome::Folds) -> std::io::Result<()> {
        edit_config(path, |doc| {
            let booth = table(doc, "booth");
            for (key, set) in folds.remembered() {
                if set.is_empty() {
                    if let Some(t) = booth.as_table_like_mut() {
                        t.remove(key);
                    }
                } else {
                    booth[key] = toml_edit::value(set.iter().collect::<toml_edit::Array>());
                }
            }
            if folds.cluster_folded() {
                booth["folded_cluster"] = toml_edit::value(true);
            } else if let Some(t) = booth.as_table_like_mut() {
                t.remove("folded_cluster");
            }
        })
    }

    /// Drop the template prompt with this name. Leaves the file alone when no
    /// such prompt was stored.
    pub fn forget_prompt(name: &str) -> std::io::Result<()> {
        Self::forget_prompt_at(&Self::path(), name)
    }

    /// [`forget_prompt`](Self::forget_prompt) against an explicit path (tests).
    ///
    /// A built-in's name is not dropped but hidden: its block becomes
    /// `hidden = true`, since without a block the built-in would come back.
    pub fn forget_prompt_at(path: &Path, name: &str) -> std::io::Result<()> {
        let builtin = crate::roles::is_builtin_prompt(name);
        if !builtin && !Self::load_from(path).0.prompts.iter().any(|p| p.name == name) {
            return Ok(());
        }
        edit_config(path, |doc| {
            let prompts = array_of_tables(doc, "prompts");
            prompts.retain(|t| str_at(t, "name") != Some(name));
            if builtin {
                let mut t = toml_edit::Table::new();
                t["name"] = toml_edit::value(name);
                t["hidden"] = toml_edit::value(true);
                prompts.push(t);
            }
        })
    }

    /// Drop a remembered machine, named by the badge its tabs carry.
    ///
    /// **The other half of [`save_remote`](Self::save_remote), and disconnecting
    /// is what calls it.** Without this, `[+ host]` wrote a block and nothing
    /// ever took one out: a machine you disconnected was gone until you
    /// detached, and back in the tab bar the moment you attached again, because
    /// the block that dialled it every morning was still in the file.
    ///
    /// The badge is what a disconnect has to hand — the tab bar is about
    /// machines, not about `[[remote]]` blocks — so it is matched the way it was
    /// derived: a block's badge is its `name`, or its destination when it has
    /// none. See [`names_machine`].
    ///
    /// Returns whether a block actually went, so the caller can say so. Silent
    /// when it was never remembered — forgetting a host adopted for the session
    /// is a no-op, not an error, because the caller cannot tell the two apart
    /// and should not have to.
    pub fn forget_remote(host: &str) -> std::io::Result<bool> {
        Self::forget_remote_at(&Self::path(), host)
    }

    /// [`forget_remote`](Self::forget_remote) against an explicit path (tests).
    pub fn forget_remote_at(path: &Path, host: &str) -> std::io::Result<bool> {
        // Nothing to forget: leave the file alone rather than rewriting it. Most
        // disconnects are of a machine that announced itself and was never
        // written down, and those must not touch — or, on a fresh install,
        // create — a config file.
        let remembered = Self::load_from(path)
            .0
            .remote
            .iter()
            .any(|r| names_machine(r.name.as_deref(), r.host.as_deref(), host));
        if !remembered {
            return Ok(false);
        }
        edit_config(path, |doc| {
            array_of_tables(doc, "remote")
                .retain(|t| !names_machine(str_at(t, "name"), str_at(t, "host"), host));
        })?;
        Ok(true)
    }
}

/// Apply `edit` to the TOML document at `path` and write it back, preserving
/// every key and comment `edit` did not touch. The write is atomic (temp file +
/// rename in the same directory), so a crash mid-save cannot truncate a config.
fn edit_config(path: &Path, edit: impl FnOnce(&mut toml_edit::DocumentMut)) -> std::io::Result<()> {
    // The config file is often absent on a fresh install, and so is its parent.
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{e}")))?;
    edit(&mut doc);

    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string())?;
    std::fs::rename(&tmp, path)
}

/// Whether a `[[remote]]` block is the machine `badge` names.
///
/// The exact inverse of how the badge was derived — [`crate::remotes`] labels a
/// block with its `name`, falling back to its destination — so a machine
/// disconnected by the name on its tabs finds the block that dialled it. The
/// destination matches too, which costs nothing and covers the blocks `[+ host]`
/// writes, since those carry no `name` at all.
///
/// A block with no `host` is a `[[remote]] socket`: somebody else's forward,
/// which the client cannot drop and so must never forget.
fn names_machine(name: Option<&str>, host: Option<&str>, badge: &str) -> bool {
    let Some(host) = host else { return false };
    host == badge || name == Some(badge)
}

/// A string-valued key of a TOML table, if it is one.
fn str_at<'t>(table: &'t toml_edit::Table, key: &str) -> Option<&'t str> {
    table.get(key).and_then(|v| v.as_str())
}

/// The named array-of-tables (`[[remote]]`), created if absent.
///
/// Same defensive shape as [`table`]: a hand-edited `remote = 5` is replaced
/// rather than indexed into, which would panic on a file the user is allowed to
/// get wrong.
fn array_of_tables<'d>(
    doc: &'d mut toml_edit::DocumentMut,
    key: &str,
) -> &'d mut toml_edit::ArrayOfTables {
    if !doc.get(key).is_some_and(|it| it.is_array_of_tables()) {
        doc[key] = toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    doc[key].as_array_of_tables_mut().expect("just created")
}

/// The named table, created (as a real `[table]`, not inline) if absent. A key
/// that is not a table at all (a hand-edited `ui = 5`) is replaced rather than
/// indexed into, which would panic.
fn table<'d>(doc: &'d mut toml_edit::DocumentMut, key: &str) -> &'d mut toml_edit::Item {
    if !doc.get(key).is_some_and(|it| it.is_table_like()) {
        doc[key] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    &mut doc[key]
}

/// Parse `#rrggbb` into an RGB triple; `None` on malformed input.
pub fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(hex, 16).ok()?;
    Some(((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The split's load-bearing invariant: one file, two structs, and each
    /// silently ignores the other's tables. If either side ever grew
    /// `deny_unknown_fields`, every real config would fail to load on that side
    /// — so this feeds a config with the *daemon's* half in it and checks that
    /// the client's own keys still arrive.
    #[test]
    fn the_daemons_half_of_the_file_parses_away() {
        let text = r##"
            [general]
            prefix = "C-a"
            default_shell = "fish"
            scrollback = 9000
            restore_bytes = 1024

            [api]
            websocket_port = 8080

            [[agents]]
            name = "claude"
            command = "claude"

            [theme]
            name = "tokyonight"

            [ui]
            left_rail = 30
        "##;
        let cfg: Config =
            toml::from_str(text).expect("the daemon's tables must not fail the parse");
        assert_eq!(cfg.general.prefix, "C-a");
        assert_eq!(cfg.theme.name, "tokyonight");
        assert_eq!(cfg.ui.left_rail, Some(30));
        // ...and the daemon's keys did not leak in as theme role overrides,
        // which is what `#[serde(flatten)]` on `Theme::colors` would do if the
        // tables were not properly separate.
        assert!(cfg.theme.role_overrides().is_empty(), "{:?}", cfg.theme.role_overrides());
    }

    #[test]
    fn theme_defaults_to_the_default_palette() {
        let cfg = Config::default();
        assert_eq!(cfg.theme.name, DEFAULT_THEME);
        assert!(cfg.theme.colors.is_empty(), "no overrides unless asked for");
        assert_eq!(cfg.theme.syntax_theme, "base16-ocean.dark");
    }

    #[test]
    fn theme_name_selects_and_extra_keys_become_overrides() {
        let text = "[theme]\nname = \"terminal\"\naccent = \"#ff8800\"\n";
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.theme.name, "terminal");
        assert_eq!(cfg.theme.role_overrides(), vec![("accent", "#ff8800")]);
    }

    /// A config written against the pre-theme four-color table still resolves,
    /// with `border`/`border_focused` mapped onto the roles that replaced them.
    #[test]
    fn legacy_theme_keys_map_to_roles() {
        let text = concat!(
            "[theme]\n",
            "border = \"#101010\"\n",
            "border_focused = \"#ff0000\"\n",
            "status_bg = \"#202020\"\n",
            "status_fg = \"#f0f0f0\"\n",
        );
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.theme.name, DEFAULT_THEME, "unnamed = default");
        assert_eq!(
            cfg.theme.role_overrides(),
            vec![
                ("rule", "#101010"),
                ("rule_focus", "#ff0000"),
                ("status_bg", "#202020"),
                ("status_fg", "#f0f0f0"),
            ]
        );
    }

    /// `syntax_theme` is a syntect theme name, not a role — it must not leak
    /// into the overrides and warn as an unknown role.
    #[test]
    fn syntax_theme_is_not_a_role_override() {
        let text = "[theme]\nsyntax_theme = \"InspiredGitHub\"\n";
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.theme.syntax_theme, "InspiredGitHub");
        assert!(cfg.theme.role_overrides().is_empty());
    }

    #[test]
    fn hex_colors() {
        assert_eq!(parse_hex_color("#7aa2f7"), Some((0x7a, 0xa2, 0xf7)));
        assert_eq!(parse_hex_color("7aa2f7"), None);
        assert_eq!(parse_hex_color("#zzz"), None);
    }

    #[test]
    fn the_update_table_defaults_to_checking_and_nothing_declined() {
        let cfg = Config::default();
        assert!(cfg.update.check, "an update you are not told about is one you do not get");
        assert_eq!(cfg.update.declined_version, None);
        assert!(!cfg.update.declined("1.1.0"));
    }

    #[test]
    fn a_declined_version_only_silences_that_version() {
        let text = "[update]\ncheck = true\ndeclined_version = \"1.1.0\"\n";
        let cfg: Config = toml::from_str(text).unwrap();
        assert!(cfg.update.declined("1.1.0"));
        // The whole point of storing the version rather than a bool: the next
        // release has to ask once of its own.
        assert!(!cfg.update.declined("1.2.0"));
        assert!(!cfg.update.declined("1.0.9"));
    }

    #[test]
    fn the_release_channel_defaults_to_stable_and_reads_dev() {
        assert_eq!(Config::default().update.channel, crate::update::Channel::Stable);

        let text = "[update]\nchannel = \"dev\"\n";
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.update.channel, crate::update::Channel::Dev);
        // The keys in this table are independent: following the dev track says
        // nothing about whether to look, or about what was turned down.
        assert!(cfg.update.check);
        assert_eq!(cfg.update.declined_version, None);
    }

    /// A misspelled channel is a parse error naming both words, which
    /// `load_from` turns into a warning. Silently reading it as stable would
    /// leave an install that believes it is on dev quietly months behind.
    #[test]
    fn a_channel_that_is_neither_word_is_reported() {
        let err = toml::from_str::<Config>("[update]\nchannel = \"beta\"\n").unwrap_err();
        let err = err.to_string();
        assert!(err.contains("stable") && err.contains("dev"), "{err}");
    }

    #[test]
    fn a_channel_is_adopted_only_where_none_was_chosen() {
        use crate::update::Channel;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[update]\ncheck = true\n").unwrap();
        Config::adopt_update_channel_at(&path, Channel::Dev).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("channel = \"dev\"") && text.contains("check = true"), "{text}");
        Config::save_update_channel_at(&path, Channel::Stable).unwrap();
        Config::adopt_update_channel_at(&path, Channel::Dev).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("channel = \"stable\""));
    }

    #[test]
    fn save_update_channel_preserves_other_content() {
        let dir = std::env::temp_dir().join(format!("butai-save-channel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# my setup\n[update]\ncheck = true\ndeclined_version = \"1.1.0\"\n")
            .unwrap();

        Config::save_update_channel_at(&path, crate::update::Channel::Dev).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my setup"), "{text}");
        // Written into the table that is already there, not a second one.
        assert_eq!(text.matches("[update]").count(), 1, "{text}");

        let (cfg, warnings) = Config::load_from(&path);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.update.channel, crate::update::Channel::Dev);
        assert!(cfg.update.check);
        assert!(cfg.update.declined("1.1.0"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_declined_version_preserves_other_content() {
        let dir = std::env::temp_dir().join(format!("butai-save-decline-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# my setup\n[general]\nprefix = \"C-a\"\n\n[ui]\nleft_rail = 30\n")
            .unwrap();

        Config::save_declined_version_at(&path, "1.1.0").unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my setup"), "{text}");
        let (cfg, warnings) = Config::load_from(&path);
        assert!(warnings.is_empty());
        assert_eq!(cfg.general.prefix, "C-a");
        assert_eq!(cfg.ui.left_rail, Some(30));
        assert!(cfg.update.declined("1.1.0"));
        // Still checking — turning one release down is not turning the feature
        // off, and the two keys have to stay independent.
        assert!(cfg.update.check);

        // Declining a later release replaces the key rather than adding a second.
        Config::save_declined_version_at(&path, "1.2.0").unwrap();
        let (cfg2, _) = Config::load_from(&path);
        assert!(cfg2.update.declined("1.2.0"));
        assert!(!cfg2.update.declined("1.1.0"));
        let text2 = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text2.matches("declined_version").count(), 1);

        // And the two writers do not tread on each other.
        Config::save_update_check_at(&path, false).unwrap();
        let (cfg3, _) = Config::load_from(&path);
        assert!(!cfg3.update.check);
        assert!(cfg3.update.declined("1.2.0"));

        // A hand-edited `update` that is not a table is replaced, not indexed
        // into — the same defence every other writer has.
        std::fs::write(&path, "update = 5\n").unwrap();
        Config::save_declined_version_at(&path, "1.3.0").unwrap();
        let (cfg4, _) = Config::load_from(&path);
        assert!(cfg4.update.declined("1.3.0"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_ui_preserves_other_content() {
        let dir = std::env::temp_dir().join(format!("butai-save-ui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "# my setup\n[general]\nprefix = \"C-a\"\n\n[theme]\nborder = \"#101010\"\n",
        )
        .unwrap();

        let geom = RailGeom { left_w: 30, right_w: 44, procs_h: Some(10), system_h: Some(6) };
        Config::save_ui_at(&path, geom).unwrap();

        // Existing keys/comments survive, and the geometry round-trips on reload.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my setup"));
        assert!(text.contains("#101010"));
        let (cfg, warnings) = Config::load_from(&path);
        assert!(warnings.is_empty());
        assert_eq!(cfg.general.prefix, "C-a");
        assert_eq!(cfg.theme.colors.get("border").map(String::as_str), Some("#101010"));
        assert_eq!(cfg.ui.left_rail, Some(30));
        assert_eq!(cfg.ui.right_rail, Some(44));
        assert_eq!(cfg.ui.procs_height, Some(10));
        assert_eq!(cfg.ui.system_height, Some(6));

        // A second save overwrites the same keys rather than duplicating them.
        Config::save_ui_at(&path, RailGeom { left_w: 20, right_w: 40, procs_h: Some(14), ..geom })
            .unwrap();
        let (cfg2, _) = Config::load_from(&path);
        assert_eq!(cfg2.ui.left_rail, Some(20));
        assert_eq!(cfg2.ui.right_rail, Some(40));
        assert_eq!(cfg2.ui.procs_height, Some(14));
        let text2 = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text2.matches("procs_height").count(), 1);

        // A hand-edited `ui` that is not a table is replaced, not indexed into.
        std::fs::write(&path, "ui = 5\n").unwrap();
        Config::save_ui_at(&path, RailGeom { left_w: 24, right_w: 36, ..geom }).unwrap();
        let (cfg3, _) = Config::load_from(&path);
        assert_eq!(cfg3.ui.left_rail, Some(24));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// `[ui] stage_settle_ms` defaults to the built-in delay, and `0` is a real
    /// value — load every row the fleet cursor passes, as before it existed.
    #[test]
    fn the_stage_settle_defaults_and_can_be_turned_off() {
        let parse = |s: &str| toml::from_str::<UiConfig>(s).unwrap().stage_settle();
        assert_eq!(parse(""), crate::scroll::STAGE_SETTLE);
        assert_eq!(parse("stage_settle_ms = 250"), std::time::Duration::from_millis(250));
        assert_eq!(parse("stage_settle_ms = 0"), std::time::Duration::ZERO);
    }

    /// `[ui] net` takes a word or a list, and the untagged enum has to tell them
    /// apart without help. The default matters as much as the parse: an
    /// unconfigured rail shows every real link, which is what makes the setting
    /// something you reach for rather than something you need.
    #[test]
    fn the_net_key_takes_a_mode_or_a_list() {
        let parse = |s: &str| toml::from_str::<UiConfig>(s).map(|u| u.net);
        assert_eq!(parse("").unwrap(), NetSelect::Mode(NetMode::All), "the default");
        assert_eq!(parse("net = \"all\"").unwrap(), NetSelect::Mode(NetMode::All));
        assert_eq!(parse("net = \"auto\"").unwrap(), NetSelect::Mode(NetMode::Auto));
        assert_eq!(
            parse("net = [\"enp1s0\", \"vpn-tunnel\"]").unwrap(),
            NetSelect::Named(vec!["enp1s0".into(), "vpn-tunnel".into()])
        );
        // An empty list is "draw none", which is a thing someone may want, and
        // is not the same as leaving the key out.
        assert_eq!(parse("net = []").unwrap(), NetSelect::Named(vec![]));
        // A word that is neither mode is an error rather than a silent "all":
        // it is a typo, and the load path turns it into a visible warning.
        assert!(parse("net = \"eth0\"").is_err(), "a bare unknown word should not parse");
    }

    /// `[ui] disks` is the same shape as `[ui] net` and has to stay that way:
    /// two keys that mean "which of these does the rail draw" and disagree about
    /// how to say it is a manual with two answers to one question.
    #[test]
    fn the_disks_key_takes_a_mode_or_a_list() {
        let parse = |s: &str| toml::from_str::<UiConfig>(s).map(|u| u.disks);
        assert_eq!(parse("").unwrap(), DiskSelect::Mode(DiskMode::All), "the default");
        assert_eq!(parse("disks = \"all\"").unwrap(), DiskSelect::Mode(DiskMode::All));
        assert_eq!(parse("disks = \"auto\"").unwrap(), DiskSelect::Mode(DiskMode::Auto));
        assert_eq!(
            parse("disks = [\"/\", \"/media/fast\"]").unwrap(),
            DiskSelect::Named(vec!["/".into(), "/media/fast".into()])
        );
        // "Draw none", for the rail that would rather spend the rows on agents.
        assert_eq!(parse("disks = []").unwrap(), DiskSelect::Named(vec![]));
        assert!(parse("disks = \"root\"").is_err(), "a bare unknown word should not parse");
    }

    /// A saved template prompt comes back on the next load, saving the same
    /// name again edits it, and forgetting it takes the block out.
    #[test]
    fn a_template_prompt_is_stored_edited_and_forgotten() {
        let dir = std::env::temp_dir().join(format!("butai-prompts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# mine\n[general]\nprefix = \"C-a\"\n").unwrap();

        Config::save_prompt_at(&path, "review", "Review this diff.").unwrap();
        Config::save_prompt_at(&path, "tests", "Write tests for:").unwrap();
        Config::save_prompt_at(&path, "review", "Review the staged diff.").unwrap();
        let cfg = Config::load_from(&path).0;
        assert_eq!(
            cfg.prompts,
            vec![
                PromptTemplate {
                    name: "review".into(),
                    text: "Review the staged diff.".into(),
                    ..Default::default()
                },
                PromptTemplate {
                    name: "tests".into(),
                    text: "Write tests for:".into(),
                    ..Default::default()
                },
            ]
        );

        Config::forget_prompt_at(&path, "review").unwrap();
        let cfg = Config::load_from(&path).0;
        assert_eq!(cfg.prompts.len(), 1);
        assert_eq!(cfg.prompts[0].name, "tests");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine") && text.contains("C-a"), "{text}");

        // A built-in has no block to drop, so forgetting one writes a hidden
        // block, and saving the name again brings it back as your text.
        Config::forget_prompt_at(&path, "watch").unwrap();
        let cfg = Config::load_from(&path).0;
        assert!(crate::roles::prompts(&cfg.prompts).iter().all(|p| p.name != "watch"));
        Config::save_prompt_at(&path, "watch", "Watch the build.").unwrap();
        let all = crate::roles::prompts(&Config::load_from(&path).0.prompts);
        let watch = all.iter().find(|p| p.name == "watch").expect("unhidden");
        assert_eq!(
            (watch.text.as_str(), watch.role.as_deref()),
            ("Watch the build.", Some("watch"))
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The fleet's order is written under `[booth]` and read back, beside
    /// whatever else the file holds.
    #[test]
    fn the_fleet_order_is_stored_and_read_back() {
        let dir = std::env::temp_dir().join(format!("butai-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# mine\n[general]\nprefix = \"C-a\"\n").unwrap();
        Config::save_fleet_order_at(&path, "needs you").unwrap();
        assert_eq!(Config::load_from(&path).0.booth.order, "needs you");
        Config::save_fleet_order_at(&path, "a-z").unwrap();
        assert_eq!(Config::load_from(&path).0.booth.order, "a-z");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine") && text.contains("C-a"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A machine connected from `[+ host]` comes back on the next start.
    ///
    /// The whole point of the feature: before this, a dialled host lived in the
    /// session's `hosts` vector and nowhere else, so quitting forgot it and only
    /// hand-written `[[remote]]` blocks survived.
    #[test]
    fn a_remembered_host_comes_back_as_a_remote_block() {
        let dir = std::env::temp_dir().join(format!(
            "butai-{}-{}",
            "a_remembered_host_come",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# my setup\n[general]\nprefix = \"C-a\"\n").unwrap();

        Config::save_remote_at(&path, None, "gpu-box", &[]).unwrap();
        let cfg = Config::load_from(&path).0;
        assert_eq!(cfg.remote.len(), 1);
        assert_eq!(cfg.remote[0].host.as_deref(), Some("gpu-box"));

        // And it did not tread on what was already there.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my setup"), "{text}");
        assert!(text.contains("C-a"), "{text}");
    }

    /// Reconnecting a machine you already have must not leave two blocks
    /// behind — and re-picking a host is the ordinary way to recover from a
    /// tunnel that dropped, so this is the common path, not an edge case.
    #[test]
    fn remembering_the_same_host_twice_writes_one_block() {
        let dir = std::env::temp_dir().join(format!(
            "butai-{}-{}",
            "remembering_the_same_h",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        Config::save_remote_at(&path, None, "gpu-box", &[]).unwrap();
        Config::save_remote_at(&path, None, "gpu-box", &[]).unwrap();
        Config::save_remote_at(&path, None, "pi-farm", &[]).unwrap();

        let cfg = Config::load_from(&path).0;
        let hosts: Vec<&str> = cfg.remote.iter().filter_map(|r| r.host.as_deref()).collect();
        assert_eq!(hosts, vec!["gpu-box", "pi-farm"]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("gpu-box").count(), 1, "duplicated: {text}");
    }

    /// A name and ssh flags survive, because they are what make the machine
    /// reachable and what the tab badge reads.
    #[test]
    fn a_remembered_host_keeps_its_name_and_ssh_args() {
        let dir = std::env::temp_dir().join(format!(
            "butai-{}-{}",
            "a_remembered_host_keep",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        Config::save_remote_at(&path, Some("gpu"), "gpu-box", &["-p".into(), "2222".into()])
            .unwrap();

        let cfg = Config::load_from(&path).0;
        assert_eq!(cfg.remote[0].name.as_deref(), Some("gpu"));
        assert_eq!(cfg.remote[0].ssh_args, vec!["-p".to_string(), "2222".to_string()]);

        // A name identical to the destination is noise, so it is not written.
        let plain = dir.join("plain.toml");
        Config::save_remote_at(&plain, Some("gpu-box"), "gpu-box", &[]).unwrap();
        assert!(Config::load_from(&plain).0.remote[0].name.is_none());
    }

    /// Forgetting drops that block and leaves the others alone.
    #[test]
    fn forgetting_a_host_removes_only_its_block() {
        let dir = std::env::temp_dir().join(format!(
            "butai-{}-{}",
            "forgetting_a_host_remo",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        Config::save_remote_at(&path, None, "gpu-box", &[]).unwrap();
        Config::save_remote_at(&path, None, "pi-farm", &[]).unwrap();

        assert!(Config::forget_remote_at(&path, "gpu-box").unwrap(), "a block went");
        let hosts: Vec<String> =
            Config::load_from(&path).0.remote.iter().filter_map(|r| r.host.clone()).collect();
        assert_eq!(hosts, vec!["pi-farm".to_string()]);

        // Forgetting one that was never remembered is a no-op, not an error:
        // the caller cannot tell a session-adopted host from a saved one.
        assert!(!Config::forget_remote_at(&path, "never-seen").unwrap(), "nothing to forget");
        assert_eq!(Config::load_from(&path).0.remote.len(), 1);
    }

    /// The bug this pair exists to close: a disconnect that does not outlive a
    /// detach.
    ///
    /// `[+ host]` writes a block, the block is dialled on every attach, and the
    /// disconnect that was supposed to end that is handed a *badge* — the name
    /// on the tabs — not a destination. A hand-written block renames itself with
    /// `name`, so matching only `host` left it in the file and the machine was
    /// back in the tab bar on the next attach, which is what "I disconnected it
    /// and it came back" was.
    #[test]
    fn a_disconnected_machine_is_forgotten_by_the_badge_its_tabs_carry() {
        let dir = std::env::temp_dir().join(format!(
            "butai-{}-{}",
            "a_disconnected_machine",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            concat!(
                "[[remote]]\n",
                "host = \"gpu-box\"\n",
                "name = \"gpu\"\n",
                "\n",
                "[[remote]]\n",
                "host = \"pi-farm\"\n",
            ),
        )
        .unwrap();

        // The badge, which is all a disconnect knows.
        assert!(Config::forget_remote_at(&path, "gpu").unwrap());
        let hosts: Vec<String> =
            Config::load_from(&path).0.remote.iter().filter_map(|r| r.host.clone()).collect();
        assert_eq!(hosts, vec!["pi-farm".to_string()], "the renamed block stayed behind");

        // And the unnamed one still answers to its destination, which is the
        // badge it carries and the only name `[+ host]` ever writes.
        assert!(Config::forget_remote_at(&path, "pi-farm").unwrap());
        assert!(Config::load_from(&path).0.remote.is_empty());
    }

    /// A `[[remote]] socket` block is somebody else's forward. The client
    /// refuses to disconnect one — it has no ssh under it to kill — so nothing
    /// may forget it either, however its badge happens to read.
    #[test]
    fn a_socket_block_is_never_forgotten() {
        let dir = std::env::temp_dir().join(format!(
            "butai-{}-{}",
            "a_socket_block_is_neve",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[[remote]]\nsocket = \"/tmp/gpu-box.sock\"\nname = \"gpu-box\"\n")
            .unwrap();

        assert!(!Config::forget_remote_at(&path, "gpu-box").unwrap());
        assert_eq!(Config::load_from(&path).0.remote.len(), 1);
    }

    /// Disconnecting a machine that announced itself must not write a config
    /// file to a machine that has never had one — it was never remembered, so
    /// there is nothing to forget and nothing to write.
    #[test]
    fn forgetting_a_machine_that_was_never_remembered_touches_nothing() {
        let dir = std::env::temp_dir().join(format!(
            "butai-{}-{}",
            "forgetting_a_machine_t",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");

        assert!(!Config::forget_remote_at(&path, "build-box").unwrap());
        assert!(!path.exists(), "a no-op must not create a config file");
    }

    /// A hand-edited `remote = 5` must not panic the writer. The config is the
    /// user's file and they are allowed to get it wrong.
    #[test]
    fn a_nonsense_remote_key_is_replaced_rather_than_indexed_into() {
        let dir = std::env::temp_dir().join(format!(
            "butai-{}-{}",
            "a_nonsense_remote_key_",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "remote = 5\n").unwrap();
        Config::save_remote_at(&path, None, "gpu-box", &[]).unwrap();
        assert_eq!(Config::load_from(&path).0.remote[0].host.as_deref(), Some("gpu-box"));
    }

    /// Pinning a default agent writes one key into `[general]` and unpinning
    /// takes it back out, both without disturbing the settings around it.
    #[test]
    fn save_default_agent_round_trips() {
        let dir = std::env::temp_dir().join(format!("butai-save-agent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "# my setup\n[general]\nprefix = \"C-a\"\nscrollback = 9000\n\n[ui]\nleft_rail = 30\n",
        )
        .unwrap();

        Config::save_default_agent_at(&path, Some("codex")).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my setup"));
        let (cfg, warnings) = Config::load_from(&path);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.general.default_agent.as_deref(), Some("codex"));
        assert_eq!(cfg.general.prefix, "C-a", "neighbouring keys untouched");
        assert_eq!(cfg.ui.left_rail, Some(30), "unrelated tables untouched");
        // `scrollback` is the *daemon's* key in the same table, and this side
        // cannot even see it — which is exactly why the write has to be
        // surgical. Asserted against the file text, since the struct has no
        // field for it.
        assert!(text.contains("scrollback = 9000"), "the daemon's key was lost:\n{text}");

        // Repinning replaces the key rather than appending a second one.
        Config::save_default_agent_at(&path, Some("gemini")).unwrap();
        let (cfg2, _) = Config::load_from(&path);
        assert_eq!(cfg2.general.default_agent.as_deref(), Some("gemini"));

        // Unpinning removes it outright, leaving a file that looks like one
        // that never set it — not `default_agent = ""`.
        Config::save_default_agent_at(&path, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("default_agent"), "{text}");
        let (cfg3, _) = Config::load_from(&path);
        assert_eq!(cfg3.general.default_agent, None);
        assert_eq!(cfg3.general.prefix, "C-a");

        // A fresh install has no config file at all: the first pin writes one.
        let fresh = dir.join("nested/config.toml");
        Config::save_default_agent_at(&fresh, Some("claude")).unwrap();
        let (cfg4, _) = Config::load_from(&fresh);
        assert_eq!(cfg4.general.default_agent.as_deref(), Some("claude"));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The page widths a border drag sets are a round trip through `[ui]`,
    /// an unset one is a missing key rather than a number, and `zen` is its
    /// own key that neither writer touches for the other.
    #[test]
    fn page_widths_and_zen_round_trip_through_ui() {
        use crate::chrome::{BoothWidths, PageWidths};
        let dir = std::env::temp_dir().join(format!("butai-page-widths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# my setup\n[ui]\nleft_rail = 30 # wide\n").unwrap();

        let widths = PageWidths {
            booth: BoothWidths { fleet: Some(48), compute: None },
            docker: Some(33),
            git: Some(61),
        };
        Config::save_page_widths_at(&path, widths).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my setup") && text.contains("# wide"), "{text}");
        assert_eq!(text.matches("[ui]").count(), 1, "{text}");
        assert!(!text.contains("booth_compute"), "an unset width is no key: {text}");
        assert!(!text.contains("zen"), "a drag wrote zen: {text}");

        let (cfg, warnings) = Config::load_from(&path);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.ui.left_rail, Some(30));
        assert_eq!(crate::chrome::page_widths_from_config(&cfg.ui), widths);
        assert!(!cfg.ui.zen);

        // Zen on its own, and the widths stay where they were.
        Config::save_zen_at(&path, true).unwrap();
        let (cfg, _) = Config::load_from(&path);
        assert!(cfg.ui.zen);
        assert_eq!(crate::chrome::page_widths_from_config(&cfg.ui), widths);

        // Back to automatic removes the key, and a second save does not
        // duplicate the ones that stay.
        let cleared = PageWidths { booth: BoothWidths::default(), ..widths };
        Config::save_page_widths_at(&path, cleared).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("booth_fleet"), "{text}");
        assert_eq!(text.matches("git_list").count(), 1, "{text}");
        let (cfg, _) = Config::load_from(&path);
        assert_eq!(crate::chrome::page_widths_from_config(&cfg.ui), cleared);
        assert!(cfg.ui.zen, "clearing a width turned zen off");

        std::fs::remove_dir_all(&dir).ok();
    }
}
